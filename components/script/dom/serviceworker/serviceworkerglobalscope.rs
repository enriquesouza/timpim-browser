/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![cfg_attr(crown, allow(crown::jscontext_first_arg))]

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, after};
#[cfg(feature = "devtools")]
use devtools_traits::DevtoolScriptControlMsg;
use dom_struct::dom_struct;
use fonts::FontContext;
use js::context::{JSContext, RawJSContext};
use js::jsapi::JS_AddInterruptCallback;
use js::jsval::UndefinedValue;
use js::realm::CurrentRealm;
use js::rust::HandleValue;
use net_traits::blob_url_store::UrlWithBlobClaim;
use net_traits::image_cache::ImageCache;
use net_traits::request::{
    CacheMode, CredentialsMode, Destination, InsecureRequestsPolicy, ParserMetadata, Referrer,
    RequestBuilder, RequestClient, RequestMode,
};
use net_traits::{CustomResponse, CustomResponseMediator, Metadata, ReferrerPolicy};
use rand::random;
use script_bindings::interfaces::HasOrigin;
use servo_base::generic_channel::{
    GenericCallback, GenericReceiver, GenericSend, GenericSender, RoutedReceiver,
};
use servo_base::id::{
    BrowsingContextId, PipelineId, ScriptEventLoopId, ServiceWorkerId, ServiceWorkerRegistrationId,
    WebViewId,
};
use servo_config::pref;
use servo_constellation_traits::{
    ScopeThings, ServiceWorkerMsg, ServiceWorkerScriptSource, StoredWorkerScript,
    WorkerGlobalScopeInit, WorkerScriptLoadOrigin, WorkerType as ConstellationWorkerType,
};
use servo_url::{MutableOrigin, ServoUrl};
use style::thread_state::{self, ThreadState};
use timers::{TimerEventRequest, TimerId};
use uuid::Uuid;

use crate::dom::abstractworker::WorkerScriptMsg;
use crate::dom::abstractworkerglobalscope::{WorkerEventLoopMethods, run_worker_event_loop};
use crate::dom::bindings::codegen::Bindings::ClientBinding::{ClientType, FrameType};
use crate::dom::bindings::codegen::Bindings::EventBinding::EventMethods;
use crate::dom::bindings::codegen::Bindings::RequestBinding::RequestMethods;
use crate::dom::bindings::codegen::Bindings::ServiceWorkerGlobalScopeBinding;
use crate::dom::bindings::codegen::Bindings::ServiceWorkerGlobalScopeBinding::ServiceWorkerGlobalScopeMethods;
use crate::dom::bindings::codegen::Bindings::WorkerBinding::WorkerType;
use crate::dom::bindings::codegen::UnionTypes::ClientOrServiceWorkerOrMessagePort;
use crate::dom::bindings::conversions::root_from_handlevalue;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::TrustedPromise;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::bindings::structuredclone;
use crate::dom::bindings::trace::{CustomTraceable, RootedTraceableBox};
use crate::dom::bindings::utils::define_all_exposed_interfaces;
use crate::dom::client::Client;
use crate::dom::csp::Violation;
#[cfg(feature = "devtools")]
use crate::dom::debugger::debuggerglobalscope::DebuggerGlobalScope;
use crate::dom::dedicatedworkerglobalscope::AutoWorkerReset;
use crate::dom::event::Event;
use crate::dom::extendableevent::ExtendableEvent;
use crate::dom::extendablemessageevent::ExtendableMessageEvent;
use crate::dom::fetch::request::Request;
use crate::dom::fetch::response::Response;
use crate::dom::globalscope::GlobalScope;
use crate::dom::headers::Guard;
use crate::dom::html::htmlscriptelement::Script;
use crate::dom::promisenativehandler::{Callback, PromiseNativeHandler};
use crate::dom::serviceworker::clients::Clients;
use crate::dom::serviceworker::fetchevent::FetchEvent;
use crate::dom::serviceworker::installevent::InstallEvent;
use crate::dom::serviceworker::serviceworkerregistration::ServiceWorkerRegistration;
#[cfg(feature = "webgpu")]
use crate::dom::webgpu::identityhub::IdentityHub;
use crate::dom::worker::TrustedWorkerAddress;
use crate::dom::workerglobalscope::{
    WorkerDebuggerGlobalScope, WorkerDevtoolsControlMsg, WorkerGlobalScope,
};
use crate::dom::{CookieStore, EventBubbles, EventCancelable, Promise, RootedPromise};
use crate::fetch::fetch::{CspViolationsProcessor, load_whole_resource};
use crate::messaging::{CommonScriptMsg, ScriptEventLoopSender};
use crate::realms::enter_auto_realm;
use crate::runtime::script_runtime::{IntroductionType, Runtime, ThreadSafeJSContext};
use crate::scripting::fetching_options::ScriptFetchOptions;
use crate::scripting::script_execution::{RethrowErrors, ScriptOptions};
use crate::scripting::script_module::{
    ModuleTree, fetch_a_module_script_graph_with_root_error,
    fetch_inline_module_script_with_destination,
};
use crate::tasks::task_queue::{QueuedTask, QueuedTaskConversion, TaskQueue};

/// Messages used to control service worker event loop
#[derive(MallocSizeOf)]
pub(crate) enum ServiceWorkerScriptMsg {
    /// Message common to all workers
    CommonWorker(WorkerScriptMsg),
    /// Message to request a custom response by the service worker
    Response(CustomResponseMediator),
    /// Wake-up call from the task queue.
    WakeUp,
    /// Message to set online state on service worker
    SetNetworkOnlineState(bool),
    /// Fire the installevent on self
    InstallEvent,
    /// Fire the activateevent on self
    ActivateEvent,
    /// Fire updatefound after earlier queued events have had a chance to run.
    ServiceWorkerUpdateFound(ServiceWorkerRegistrationId),
}

impl QueuedTaskConversion for ServiceWorkerScriptMsg {
    fn pipeline_id(&self) -> Option<PipelineId> {
        // Workers always return None, since the pipeline_id is only used to check for document activity,
        // and this check does not apply to worker event-loops.
        None
    }

    fn into_queued_task(self) -> Option<QueuedTask> {
        let script_msg = match self {
            ServiceWorkerScriptMsg::CommonWorker(WorkerScriptMsg::Common(script_msg)) => script_msg,
            _ => return None,
        };
        let (event_category, task, pipeline_id, task_source) = match script_msg {
            CommonScriptMsg::Task(category, boxed, pipeline_id, task_source) => {
                (category, boxed, pipeline_id, task_source)
            },
            _ => return None,
        };
        Some(QueuedTask {
            worker: None,
            event_category,
            task,
            pipeline_id,
            task_source,
        })
    }

    fn from_queued_task(queued_task: QueuedTask) -> Self {
        let script_msg = CommonScriptMsg::Task(
            queued_task.event_category,
            queued_task.task,
            queued_task.pipeline_id,
            queued_task.task_source,
        );
        ServiceWorkerScriptMsg::CommonWorker(WorkerScriptMsg::Common(script_msg))
    }

    fn inactive_msg() -> Self {
        // Inactive is only relevant in the context of a browsing-context event-loop.
        panic!("Workers should never receive messages marked as inactive");
    }

    fn wake_up_msg() -> Self {
        ServiceWorkerScriptMsg::WakeUp
    }

    fn is_wake_up(&self) -> bool {
        matches!(self, ServiceWorkerScriptMsg::WakeUp)
    }
}

/// Messages sent from the owning registration.
pub(crate) enum ServiceWorkerControlMsg {
    ServiceWorkerUpdateFound(ServiceWorkerRegistrationId),
    /// Shutdown.
    Exit,
}

pub(crate) enum MixedMessage {
    ServiceWorker(ServiceWorkerScriptMsg),
    #[cfg(feature = "devtools")]
    Devtools(DevtoolScriptControlMsg),
    Control(ServiceWorkerControlMsg),
    Timer,
}

struct ServiceWorkerCspProcessor {}

impl CspViolationsProcessor for ServiceWorkerCspProcessor {
    fn process_csp_violations(&self, _cx: &mut JSContext, _violations: Vec<Violation>) {}
}

#[derive(MallocSizeOf)]
struct PendingModuleFetch {
    script_url: ServoUrl,
    bytes: Vec<u8>,
    metadata: Metadata,
}

#[dom_struct]
pub(crate) struct ServiceWorkerGlobalScope {
    workerglobalscope: WorkerGlobalScope,

    worker_type: WorkerType,

    #[no_trace]
    pending_script_messages: RefCell<Vec<ServiceWorkerScriptMsg>>,

    #[no_trace]
    #[ignore_malloc_size_of = "Pending service worker module fetch"]
    pending_module_fetch: RefCell<Option<PendingModuleFetch>>,

    module_evaluation_pending: Cell<bool>,

    module_evaluation_reported: Cell<bool>,

    #[no_trace]
    task_queue: TaskQueue<ServiceWorkerScriptMsg>,

    own_sender: Sender<ServiceWorkerScriptMsg>,

    /// A port on which a single "time-out" message can be received,
    /// indicating the sw should stop running,
    /// while still draining the task-queue
    // and running all enqueued, and not cancelled, tasks.
    #[no_trace]
    time_out_port: RefCell<Receiver<Instant>>,

    #[no_trace]
    idle_timeout: Duration,

    #[no_trace]
    #[ignore_malloc_size_of = "Arc<AtomicBool>"]
    timed_out: Arc<AtomicBool>,

    #[no_trace]
    idle_timer_id: Cell<Option<TimerId>>,

    timeout_reported: Cell<bool>,

    #[no_trace]
    swmanager_sender: GenericSender<ServiceWorkerMsg>,

    #[no_trace]
    scope_url: ServoUrl,

    #[ignore_malloc_size_of = "ImageCache"]
    #[no_trace]
    image_cache: Arc<dyn ImageCache>,

    /// A receiver of control messages,
    /// currently only used to signal shutdown.
    #[no_trace]
    control_receiver: Receiver<ServiceWorkerControlMsg>,

    #[no_trace]
    worker_id: ServiceWorkerId,

    /// Used to mimic the intent of
    /// <https://w3c.github.io/ServiceWorker/#dfn-containing-service-worker-registration>
    #[no_trace]
    registration_id: ServiceWorkerRegistrationId,

    /// <https://cookiestore.spec.whatwg.org/#globals>
    cookie_store: MutNullableDom<CookieStore>,

    /// <https://w3c.github.io/ServiceWorker/#service-worker-global-scope-clients>
    clients: MutNullableDom<Clients>,
}

impl WorkerEventLoopMethods for ServiceWorkerGlobalScope {
    type WorkerMsg = ServiceWorkerScriptMsg;
    type ControlMsg = ServiceWorkerControlMsg;
    type Event = MixedMessage;

    fn task_queue(&self) -> &TaskQueue<ServiceWorkerScriptMsg> {
        &self.task_queue
    }

    fn handle_event(&self, event: MixedMessage, cx: &mut JSContext) -> bool {
        self.handle_mixed_message(event, cx)
    }

    fn handle_worker_post_event(
        &self,
        _worker: &TrustedWorkerAddress,
    ) -> Option<AutoWorkerReset<'_>> {
        None
    }

    fn from_control_msg(msg: ServiceWorkerControlMsg) -> MixedMessage {
        MixedMessage::Control(msg)
    }

    fn from_worker_msg(msg: ServiceWorkerScriptMsg) -> MixedMessage {
        MixedMessage::ServiceWorker(msg)
    }

    #[cfg(feature = "devtools")]
    fn from_devtools_msg(msg: DevtoolScriptControlMsg) -> MixedMessage {
        MixedMessage::Devtools(msg)
    }

    fn from_timer_msg() -> MixedMessage {
        MixedMessage::Timer
    }

    fn control_receiver(&self) -> &Receiver<ServiceWorkerControlMsg> {
        &self.control_receiver
    }
}

fn complete_module_script(
    cx: &mut JSContext,
    worker_scope: &WorkerGlobalScope,
    service_worker_scope: &ServiceWorkerGlobalScope,
    script_url: ServoUrl,
    module_tree: Option<Rc<ModuleTree>>,
) {
    let Some(module) = module_tree else {
        service_worker_scope.fail_module_evaluation();
        return;
    };
    if module.has_rethrow_error() {
        service_worker_scope.fail_module_evaluation();
        return;
    }

    let fetched_script = module.take_fetched_script(cx.no_gc());
    module.set_evaluation_callback(
        cx.no_gc(),
        Box::new(|cx, global, result| {
            let Some(service_worker_scope) = global.downcast::<ServiceWorkerGlobalScope>() else {
                return;
            };
            match result {
                Ok(()) => service_worker_scope.finish_module_evaluation(cx),
                Err(_) => service_worker_scope.fail_module_evaluation(),
            }
        }),
    );

    let script = Script::Module(RootedTraceableBox::new(module));

    // `on_complete` starts module evaluation, but its promise may still be
    // pending. Keep the fetched response and queued messages until that
    // promise fulfills; a rejection must not persist or release either one.
    service_worker_scope.begin_module_evaluation(script_url, fetched_script);
    worker_scope.on_complete(cx, Some(script));
}

#[allow(clippy::too_many_arguments)]
fn fetch_service_worker_module(
    cx: &mut JSContext,
    global_scope: &GlobalScope,
    worker_scope: DomRoot<WorkerGlobalScope>,
    service_worker_scope: DomRoot<ServiceWorkerGlobalScope>,
    url: UrlWithBlobClaim,
    request_client: RequestClient,
    referrer: Referrer,
    referrer_policy: ReferrerPolicy,
    stored_fallback: Option<(ServoUrl, Vec<u8>)>,
) {
    let global_scope_root = DomRoot::from_ref(global_scope);
    let script_url = url.url().clone();
    let callback_worker_scope = worker_scope.clone();
    let callback_service_worker_scope = service_worker_scope.clone();

    let root_error_worker_scope = callback_worker_scope.clone();
    let root_error_service_worker_scope = callback_service_worker_scope.clone();
    let root_error_script_url = script_url.clone();
    let root_error_fallback = stored_fallback.clone();
    let root_error_global_scope = global_scope_root.clone();

    fetch_a_module_script_graph_with_root_error(
        cx,
        global_scope,
        url,
        request_client,
        Destination::ServiceWorker,
        referrer,
        referrer_policy,
        CredentialsMode::Include,
        Some(IntroductionType::WORKER),
        move |cx| {
            if let Some((url, bytes)) = root_error_fallback.as_ref() {
                let source = String::from_utf8_lossy(bytes);
                let worker_scope = root_error_worker_scope.clone();
                let service_worker_scope = root_error_service_worker_scope.clone();
                let script_url = root_error_script_url.clone();
                // The inline loader retains another RootedTraceableBox in
                // its completion closure until the async callback returns.
                let _module = fetch_inline_module_script_with_destination(
                    cx,
                    &root_error_global_scope,
                    source,
                    url.clone(),
                    ScriptFetchOptions {
                        credentials_mode: CredentialsMode::Include,
                        referrer_policy,
                        ..Default::default()
                    },
                    1,
                    Some(IntroductionType::WORKER),
                    Destination::ServiceWorker,
                    move |cx, module_tree| {
                        complete_module_script(
                            cx,
                            &worker_scope,
                            &service_worker_scope,
                            script_url.clone(),
                            module_tree,
                        );
                    },
                );
                return;
            }
            complete_module_script(
                cx,
                &root_error_worker_scope,
                &root_error_service_worker_scope,
                root_error_script_url.clone(),
                None,
            );
        },
        move |cx, module_tree| {
            complete_module_script(
                cx,
                &callback_worker_scope,
                &callback_service_worker_scope,
                script_url.clone(),
                module_tree,
            );
        },
    );
}

fn cache_mode_from_headers(headers: &http::HeaderMap) -> CacheMode {
    let mut mode = CacheMode::Default;
    for value in headers.get_all(http::header::CACHE_CONTROL) {
        let Ok(text) = value.to_str() else { continue };
        for directive in text.split(',').map(|part| part.trim()) {
            if directive.eq_ignore_ascii_case("no-store") {
                return CacheMode::NoStore;
            }
            if directive.eq_ignore_ascii_case("only-if-cached") {
                mode = CacheMode::OnlyIfCached;
            } else if directive.eq_ignore_ascii_case("no-cache") ||
                directive.eq_ignore_ascii_case("max-age=0")
            {
                mode = CacheMode::NoCache;
            }
        }
    }
    if mode == CacheMode::Default &&
        headers
            .get(http::header::PRAGMA)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("no-cache"))
    {
        return CacheMode::NoCache;
    }
    mode
}

fn request_mode_from_headers(headers: &http::HeaderMap) -> RequestMode {
    match headers
        .get("sec-fetch-mode")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim())
    {
        Some(m) if m.eq_ignore_ascii_case("navigate") => RequestMode::Navigate,
        Some(m) if m.eq_ignore_ascii_case("same-origin") => RequestMode::SameOrigin,
        Some(m) if m.eq_ignore_ascii_case("no-cors") => RequestMode::NoCors,
        Some(m) if m.eq_ignore_ascii_case("cors") => RequestMode::CorsMode,
        _ => RequestMode::CorsMode,
    }
}

fn destination_from_headers(headers: &http::HeaderMap) -> Destination {
    match headers
        .get("sec-fetch-dest")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim())
    {
        Some(d) if d.eq_ignore_ascii_case("document") => Destination::Document,
        Some(d) if d.eq_ignore_ascii_case("iframe") => Destination::IFrame,
        Some(d) if d.eq_ignore_ascii_case("script") => Destination::Script,
        Some(d) if d.eq_ignore_ascii_case("style") => Destination::Style,
        Some(d) if d.eq_ignore_ascii_case("image") => Destination::Image,
        Some(d) if d.eq_ignore_ascii_case("font") => Destination::Font,
        Some(d) if d.eq_ignore_ascii_case("audio") => Destination::Audio,
        Some(d) if d.eq_ignore_ascii_case("video") => Destination::Video,
        Some(d) if d.eq_ignore_ascii_case("worker") => Destination::Worker,
        Some(d) if d.eq_ignore_ascii_case("sharedworker") => Destination::SharedWorker,
        Some(d) if d.eq_ignore_ascii_case("serviceworker") => Destination::ServiceWorker,
        Some(d) if d.eq_ignore_ascii_case("manifest") => Destination::Manifest,
        _ => Destination::None,
    }
}

impl ServiceWorkerGlobalScope {
    #[allow(clippy::too_many_arguments)]
    fn new_inherited(
        init: WorkerGlobalScopeInit,
        registration_id: ServiceWorkerRegistrationId,
        browsing_context_id: BrowsingContextId,
        webview_id: WebViewId,
        worker_url: ServoUrl,
        from_devtools_receiver: Option<RoutedReceiver<WorkerDevtoolsControlMsg>>,
        runtime: Runtime,
        own_sender: Sender<ServiceWorkerScriptMsg>,
        receiver: Receiver<ServiceWorkerScriptMsg>,
        time_out_port: Receiver<Instant>,
        idle_timeout: Duration,
        swmanager_sender: GenericSender<ServiceWorkerMsg>,
        scope_url: ServoUrl,
        control_receiver: Receiver<ServiceWorkerControlMsg>,
        closing: Arc<AtomicBool>,
        font_context: Arc<FontContext>,
        image_cache: Arc<dyn ImageCache>,
        worker_id: ServiceWorkerId,
        worker_type: WorkerType,
    ) -> ServiceWorkerGlobalScope {
        ServiceWorkerGlobalScope {
            workerglobalscope: WorkerGlobalScope::new_inherited(
                init,
                webview_id,
                browsing_context_id,
                DOMString::new(),
                worker_type,
                worker_url,
                runtime,
                from_devtools_receiver,
                closing,
                #[cfg(feature = "webgpu")]
                Arc::new(IdentityHub::default()),
                // FIXME: investigate what environment this value comes from for service workers.
                InsecureRequestsPolicy::DoNotUpgrade,
                font_context,
                Some(ScriptEventLoopSender::ServiceWorker(own_sender.clone())),
                image_cache.codec(),
            ),
            worker_type,
            pending_script_messages: RefCell::new(Vec::new()),
            pending_module_fetch: RefCell::new(None),
            module_evaluation_pending: Cell::new(false),
            module_evaluation_reported: Cell::new(false),
            task_queue: TaskQueue::new(receiver),
            own_sender,
            time_out_port: RefCell::new(time_out_port),
            idle_timeout,
            timed_out: Arc::new(AtomicBool::new(false)),
            idle_timer_id: Cell::new(None),
            timeout_reported: Cell::new(false),
            swmanager_sender,
            scope_url,
            control_receiver,
            worker_id,
            registration_id,
            image_cache,
            cookie_store: Default::default(),
            clients: Default::default(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        init: WorkerGlobalScopeInit,
        registration_id: ServiceWorkerRegistrationId,
        browsing_context_id: BrowsingContextId,
        webview_id: WebViewId,
        worker_url: ServoUrl,
        from_devtools_receiver: Option<RoutedReceiver<WorkerDevtoolsControlMsg>>,
        runtime: Runtime,
        own_sender: Sender<ServiceWorkerScriptMsg>,
        receiver: Receiver<ServiceWorkerScriptMsg>,
        time_out_port: Receiver<Instant>,
        idle_timeout: Duration,
        swmanager_sender: GenericSender<ServiceWorkerMsg>,
        scope_url: ServoUrl,
        control_receiver: Receiver<ServiceWorkerControlMsg>,
        closing: Arc<AtomicBool>,
        font_context: Arc<FontContext>,
        image_cache: Arc<dyn ImageCache>,
        debugger_global: Option<&WorkerDebuggerGlobalScope>,
        worker_id: ServiceWorkerId,
        worker_type: WorkerType,
        cx: &mut JSContext,
    ) -> DomRoot<ServiceWorkerGlobalScope> {
        let scope = Box::new(ServiceWorkerGlobalScope::new_inherited(
            init,
            registration_id,
            browsing_context_id,
            webview_id,
            worker_url,
            from_devtools_receiver,
            runtime,
            own_sender,
            receiver,
            time_out_port,
            idle_timeout,
            swmanager_sender,
            scope_url,
            control_receiver,
            closing,
            font_context,
            image_cache,
            worker_id,
            worker_type,
        ));
        let scope = ServiceWorkerGlobalScopeBinding::Wrap::<crate::DomTypeHolder>(
            cx,
            &scope.origin(),
            scope,
        );
        #[cfg(feature = "devtools")]
        scope
            .upcast::<WorkerGlobalScope>()
            .init_debugger_global(debugger_global, cx);

        scope
    }

    /// <https://w3c.github.io/ServiceWorker/#run-service-worker-algorithm>
    #[expect(unsafe_code)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run_serviceworker_scope(
        registration_id: ServiceWorkerRegistrationId,
        scope_things: ScopeThings,
        own_sender: Sender<ServiceWorkerScriptMsg>,
        receiver: Receiver<ServiceWorkerScriptMsg>,
        devtools_receiver: Option<GenericReceiver<WorkerDevtoolsControlMsg>>,
        swmanager_sender: GenericSender<ServiceWorkerMsg>,
        scope_url: ServoUrl,
        control_receiver: Receiver<ServiceWorkerControlMsg>,
        context_sender: Sender<ThreadSafeJSContext>,
        closing: Arc<AtomicBool>,
        font_context: Arc<FontContext>,
        image_cache: Arc<dyn ImageCache>,
        worker_id: ServiceWorkerId,
    ) -> std::io::Result<JoinHandle<()>> {
        let ScopeThings {
            script_url,
            worker_type,
            init,
            worker_load_origin,
            browsing_context_id,
            webview_id,
            script_source,
            ..
        } = scope_things;

        let worker_type = match worker_type {
            ConstellationWorkerType::Classic => WorkerType::Classic,
            ConstellationWorkerType::Module => WorkerType::Module,
        };
        let serialized_worker_url = script_url.to_string();
        let origin = scope_url.origin();
        thread::Builder::new()
            .name(format!("SW:{}", script_url.debug_compact()))
            .spawn(move || {
                thread_state::initialize(ThreadState::SCRIPT | ThreadState::IN_WORKER);
                // There is no parent event loop to inherit from:
                // the service worker manager thread has none installed,
                // so each service worker gets its own, like shared workers do.
                ScriptEventLoopId::install(ScriptEventLoopId::new());
                let script_event_loop_sender =
                    ScriptEventLoopSender::ServiceWorker(own_sender.clone());
                let runtime = Runtime::new(Some(script_event_loop_sender.clone()));
                // SAFETY: We are in a new thread, so this first cx.
                // It is OK to have it separated of runtime here,
                // because it will never outlive it (runtime destruction happens at the end of this function
                let mut cx = unsafe { runtime.cx() };
                let cx = &mut cx;
                let context_for_interrupt = runtime.thread_safe_js_context();
                let _ = context_sender.send(context_for_interrupt);

                let WorkerScriptLoadOrigin {
                    referrer_url,
                    referrer_policy,
                    pipeline_id,
                } = worker_load_origin;

                #[cfg(feature = "devtools")]
                let debugger_global = DebuggerGlobalScope::new_if_needed(
                    cx,
                    pipeline_id,
                    &init.to_devtools_sender,
                    &init.from_devtools_sender,
                    &init.mem_profiler_chan,
                    &init.time_profiler_chan,
                    &init.script_to_constellation_chan,
                    &init.script_to_embedder_chan,
                    &init.resource_threads,
                    &init.storage_threads,
                    #[cfg(feature = "webgpu")]
                    &Arc::new(IdentityHub::default()),
                );

                // Service workers are time limited
                // https://w3c.github.io/ServiceWorker/#service-worker-lifetime
                let sw_lifetime_timeout = pref!(dom_serviceworker_timeout_seconds) as u64;
                let idle_timeout = Duration::from_secs(sw_lifetime_timeout);
                let time_out_port = after(idle_timeout);

                #[cfg(feature = "devtools")]
                let devtools_mpsc_port =
                    devtools_receiver.map(|receiver| receiver.route_preserving_errors());
                #[cfg(not(feature = "devtools"))]
                let devtools_mpsc_port = None;
                #[cfg(feature = "devtools")]
                let debugger_global_for_scope = debugger_global.as_deref();
                #[cfg(not(feature = "devtools"))]
                let debugger_global_for_scope: Option<&WorkerDebuggerGlobalScope> = None;

                let resource_threads_sender = init.resource_threads.sender();
                #[cfg(feature = "devtools")]
                let devtools_enabled = init.to_devtools_sender.is_some();
                // Kept aside so a successful script fetch below can report
                // its bytes back to the manager for persistence.
                let swmanager_sender_for_store = swmanager_sender.clone();
                let scope_url_for_store = scope_url.clone();
                let service_worker_global_scope = ServiceWorkerGlobalScope::new(
                    init,
                    registration_id,
                    browsing_context_id,
                    webview_id,
                    script_url.clone(),
                    devtools_mpsc_port,
                    runtime,
                    own_sender,
                    receiver,
                    time_out_port,
                    idle_timeout,
                    swmanager_sender,
                    scope_url,
                    control_receiver,
                    closing,
                    font_context,
                    image_cache,
                    debugger_global_for_scope,
                    worker_id,
                    worker_type,
                    cx,
                );

                let worker_global_scope = service_worker_global_scope.upcast::<WorkerGlobalScope>();
                let global_scope = service_worker_global_scope.upcast::<GlobalScope>();

                #[cfg(feature = "devtools")]
                if devtools_enabled && let Some(debugger_global) = &debugger_global {
                    debugger_global.fire_add_debuggee(
                        cx,
                        global_scope,
                        pipeline_id,
                        Some(worker_global_scope.worker_id()),
                    );
                }

                let referrer = referrer_url
                    .map(Referrer::ReferrerUrl)
                    .unwrap_or_else(|| global_scope.get_referrer());

                // A persisted copy only backstops a failed fetch: a
                // successful network answer always wins, so the stored
                // copy can never go permanently stale.
                let stored_fallback = match script_source {
                    ServiceWorkerScriptSource::FetchWithStoredFallback(stored)
                        if stored.script_url == script_url =>
                    {
                        Some((stored.final_url, stored.bytes))
                    },
                    _ => None,
                };

                if worker_type == WorkerType::Module {
                    let request_client = global_scope.request_client(Some(cx.no_gc()));
                    let Ok(url_with_blob_claim) = UrlWithBlobClaim::for_url(script_url.clone())
                    else {
                        error!(
                            "Cannot load module service worker with invalid/blob URL {}",
                            serialized_worker_url
                        );
                        service_worker_global_scope.fail_module_evaluation();
                        global_scope.tear_down();
                        worker_global_scope.clear_js_runtime();
                        return;
                    };
                    fetch_service_worker_module(
                        cx,
                        global_scope,
                        DomRoot::from_ref(worker_global_scope),
                        DomRoot::from_ref(&*service_worker_global_scope),
                        url_with_blob_claim,
                        request_client,
                        referrer,
                        referrer_policy,
                        stored_fallback.clone(),
                    );
                } else {
                    let Ok(url_with_blob_claim) = UrlWithBlobClaim::for_url(script_url.clone())
                    else {
                        error!(
                            "Cannot load service worker with invalid/blob URL {}",
                            serialized_worker_url
                        );
                        worker_global_scope.close();
                        global_scope.tear_down();
                        worker_global_scope.clear_js_runtime();
                        return;
                    };
                    let (url, source, to_store) = {
                        let request = RequestBuilder::new(
                            Some(webview_id),
                            url_with_blob_claim,
                            referrer,
                        )
                        .destination(Destination::ServiceWorker)
                        .credentials_mode(CredentialsMode::Include)
                        .parser_metadata(ParserMetadata::NotParserInserted)
                        .use_url_credentials(true)
                        .pipeline_id(Some(pipeline_id))
                        .referrer_policy(referrer_policy)
                        // TODO: Use policy container from ScopeThings
                        .policy_container(global_scope.policy_container())
                        .origin(origin);

                        let load_result = load_whole_resource(
                            request,
                            &resource_threads_sender,
                            service_worker_global_scope.upcast(),
                            &ServiceWorkerCspProcessor {},
                            cx,
                        );
                        match load_result {
                            Err(_) => match stored_fallback {
                                Some((url, bytes)) => (url, bytes, None),
                                None => {
                                    error!("error loading script {}", serialized_worker_url);
                                    worker_global_scope.close();
                                    global_scope.tear_down();
                                    worker_global_scope.clear_js_runtime();
                                    return;
                                },
                            },
                            Ok((metadata, bytes, _)) => {
                                // Prepare the copy to persist once this
                                // script has actually run. Only 2xx
                                // responses qualify: an error page must
                                // never overwrite a good stored copy. The
                                // send happens after evaluation, below.
                                let raw_status = metadata.status.raw_code();
                                let to_store = (200..300).contains(&raw_status).then(|| {
                                    let headers: Vec<(String, String)> = metadata
                                        .headers
                                        .as_deref()
                                        .map(|headers| {
                                            headers
                                                .iter()
                                                .map(|(name, value)| {
                                                    (
                                                        name.as_str().to_owned(),
                                                        value
                                                            .to_str()
                                                            .unwrap_or_default()
                                                            .to_owned(),
                                                    )
                                                })
                                                .collect()
                                        })
                                        .unwrap_or_default();
                                    let content_type = headers
                                        .iter()
                                        .find(|(name, _)| {
                                            name.eq_ignore_ascii_case("content-type")
                                        })
                                        .map(|(_, value)| value.clone());
                                    StoredWorkerScript {
                                        script_url: script_url.clone(),
                                        final_url: metadata.final_url.clone(),
                                        bytes: bytes.clone(),
                                        headers,
                                        status_code: Some(raw_status),
                                        content_type,
                                    }
                                });
                                (metadata.final_url, bytes, to_store)
                            },
                        }
                    };

                    unsafe {
                        // Handle interrupt requests
                        JS_AddInterruptCallback(cx.raw_cx(), Some(interrupt_callback));
                    }

                    {
                        // TODO: use AutoWorkerReset as in dedicated worker?
                        let mut realm = enter_auto_realm(cx, worker_global_scope);
                        let mut realm = realm.current_realm();
                        define_all_exposed_interfaces(&mut realm, global_scope);

                        let script = global_scope.create_a_classic_script(
                            &mut realm,
                            String::from_utf8_lossy(&source),
                            url,
                            ScriptOptions::External,
                            ScriptFetchOptions::default(),
                            Some(IntroductionType::WORKER),
                            1,
                        );
                        let ran = global_scope.run_a_classic_script(
                            &mut realm,
                            script,
                            RethrowErrors::No,
                            None, // return_value
                        );
                        // Persist only a script that actually ran: one
                        // that failed to compile or threw would otherwise
                        // be replayed from the stored copy forever.
                        if ran.is_ok() {
                            if let Some(stored) = to_store {
                                if swmanager_sender_for_store
                                    .send(ServiceWorkerMsg::StoreFetchedScript {
                                        scope_url: scope_url_for_store,
                                        script: stored,
                                        worker_type: ConstellationWorkerType::Classic,
                                    })
                                    .is_err()
                                {
                                    warn!(
                                        "Failed to send fetched script to the service worker manager."
                                    );
                                }
                            }
                        }
                    }
                }

                let reporter_name = format!("service-worker-reporter-{}", random::<u64>());
                service_worker_global_scope.schedule_idle_timeout();
                global_scope.mem_profiler_chan().run_with_memory_reporting(
                    || {
                        // Step 18, Run the responsible event loop specified
                        // by inside settings until it is destroyed.
                        // The worker processing model remains on this step
                        // until the event loop is destroyed,
                        // which happens after the closing flag is set to true,
                        // or until the worker has run beyond its allocated time.
                        while !worker_global_scope.is_closing() &&
                            !service_worker_global_scope.has_timed_out()
                        {
                            run_worker_event_loop(&*service_worker_global_scope, None, cx);
                        }
                    },
                    reporter_name,
                    script_event_loop_sender,
                    CommonScriptMsg::CollectReports,
                );

                if service_worker_global_scope.has_timed_out() {
                    service_worker_global_scope.report_timeout_if_needed();
                }

                // Ensure any buffered fetch responses fall through cleanly and
                // an unreported module evaluation failure rejects its job.
                service_worker_global_scope.drain_pending_fetch_responses();
                if worker_type == WorkerType::Module {
                    service_worker_global_scope.report_module_evaluation_if_needed(false);
                }

                global_scope.tear_down();
                worker_global_scope.clear_js_runtime();
            })
    }

    fn schedule_idle_timeout(&self) {
        if self.timed_out.load(Ordering::SeqCst) {
            return;
        }
        {
            let mut scheduler = self.upcast::<WorkerGlobalScope>().timer_scheduler();
            if let Some(timer_id) = self.idle_timer_id.take() {
                scheduler.cancel_timer(timer_id);
            }
            let timed_out = Arc::clone(&self.timed_out);
            let timer_id = scheduler.schedule_timer(TimerEventRequest {
                callback: Box::new(move || {
                    timed_out.store(true, Ordering::SeqCst);
                }),
                duration: self.idle_timeout,
            });
            self.idle_timer_id.set(Some(timer_id));
        }
        *self.time_out_port.borrow_mut() = after(self.idle_timeout);
    }

    fn report_timeout_if_needed(&self) {
        if self.timeout_reported.replace(true) {
            return;
        }
        let _ = self
            .swmanager_sender
            .send(ServiceWorkerMsg::Timeout(self.scope_url.clone()));
    }

    fn handle_mixed_message(&self, msg: MixedMessage, cx: &mut JSContext) -> bool {
        match msg {
            #[cfg(feature = "devtools")]
            MixedMessage::Devtools(msg) => self
                .upcast::<WorkerGlobalScope>()
                .handle_devtools_message(msg, cx),
            MixedMessage::ServiceWorker(msg) => {
                if !matches!(msg, ServiceWorkerScriptMsg::WakeUp) {
                    self.schedule_idle_timeout();
                }
                self.handle_script_event(msg, cx);
            },
            MixedMessage::Control(ServiceWorkerControlMsg::Exit) => {
                return false;
            },
            MixedMessage::Control(ServiceWorkerControlMsg::ServiceWorkerUpdateFound(
                registration_id,
            )) => {
                if self
                    .own_sender
                    .send(ServiceWorkerScriptMsg::ServiceWorkerUpdateFound(
                        registration_id,
                    ))
                    .is_err()
                {
                    warn!("Failed to queue service worker update found event.");
                }
            },
            MixedMessage::Timer => {
                if self.has_timed_out() {
                    self.report_timeout_if_needed();
                    return false;
                }
            },
        }
        true
    }

    fn has_timed_out(&self) -> bool {
        if self.timed_out.load(Ordering::SeqCst) {
            return true;
        }
        if self.time_out_port.borrow().try_recv().is_ok() {
            self.timed_out.store(true, Ordering::SeqCst);
            return true;
        }
        false
    }

    fn begin_module_evaluation(
        &self,
        script_url: ServoUrl,
        fetched_script: Option<(Vec<u8>, Metadata)>,
    ) {
        *self.pending_module_fetch.borrow_mut() =
            fetched_script.map(|(bytes, metadata)| PendingModuleFetch {
                script_url,
                bytes,
                metadata,
            });
        self.module_evaluation_pending.set(true);
    }

    pub(crate) fn is_module_evaluation_pending(&self) -> bool {
        self.module_evaluation_pending.get()
    }

    fn report_module_evaluation_if_needed(&self, succeeded: bool) {
        if self.module_evaluation_reported.replace(true) {
            return;
        }
        if self
            .swmanager_sender
            .send(ServiceWorkerMsg::ModuleEvaluationFinished {
                worker_id: self.worker_id,
                succeeded,
            })
            .is_err()
        {
            warn!("Failed to report module evaluation result to the service worker manager.");
        }
    }

    fn drain_pending_fetch_responses(&self) {
        let pending = std::mem::take(&mut *self.pending_script_messages.borrow_mut());
        for msg in pending {
            if let ServiceWorkerScriptMsg::Response(mediator) = msg {
                let _ = mediator.response_chan.send(None);
            }
        }
    }

    pub(crate) fn finish_module_evaluation(&self, cx: &mut JSContext) {
        let pending_fetch = self.pending_module_fetch.borrow_mut().take();
        // Notify the manager that evaluation succeeded BEFORE sending
        // StoreFetchedScript so the registration's worker_type/worker slots
        // are updated before the stored script check runs.
        self.report_module_evaluation_if_needed(true);
        if let Some(pending) = pending_fetch {
            self.store_fetched_module_script(pending.script_url, pending.bytes, pending.metadata);
        }
        self.module_evaluation_pending.set(false);
        self.run_pending_script_messages(cx);
    }

    pub(crate) fn fail_module_evaluation(&self) {
        self.pending_module_fetch.borrow_mut().take();
        self.drain_pending_fetch_responses();
        self.report_module_evaluation_if_needed(false);
        // Keep the gate closed so a rejected evaluation, including a rejected
        // top-level await, cannot release queued messages.
        self.upcast::<WorkerGlobalScope>().close();
    }

    fn store_fetched_module_script(
        &self,
        script_url: ServoUrl,
        bytes: Vec<u8>,
        metadata: Metadata,
    ) {
        let raw_status = metadata.status.raw_code();
        if !(200..300).contains(&raw_status) {
            return;
        }
        let headers: Vec<(String, String)> = metadata
            .headers
            .as_deref()
            .map(|headers| {
                headers
                    .iter()
                    .map(|(name, value)| {
                        (
                            name.as_str().to_owned(),
                            value.to_str().unwrap_or_default().to_owned(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let content_type = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map(|(_, value)| value.clone());
        let worker_type = if self.worker_type == WorkerType::Module {
            ConstellationWorkerType::Module
        } else {
            ConstellationWorkerType::Classic
        };
        let stored = StoredWorkerScript {
            script_url,
            final_url: metadata.final_url.clone(),
            bytes,
            headers,
            status_code: Some(raw_status),
            content_type,
        };
        if self
            .swmanager_sender
            .send(ServiceWorkerMsg::StoreFetchedScript {
                scope_url: self.scope_url.clone(),
                script: stored,
                worker_type,
            })
            .is_err()
        {
            warn!("Failed to send fetched module script to the service worker manager.");
        }
    }

    fn run_pending_script_messages(&self, cx: &mut JSContext) {
        let pending = std::mem::take(&mut *self.pending_script_messages.borrow_mut());
        for msg in pending {
            self.handle_script_event(msg, cx);
        }
    }

    fn handle_script_event(&self, msg: ServiceWorkerScriptMsg, cx: &mut JSContext) {
        // Common worker tasks (networking responses for module script fetching,
        // timers, and fetch/IDB callbacks needed by top-level await) and
        // WakeUp must ALWAYS run immediately; only service-worker lifecycle /
        // external events wait until module evaluation completes.
        match msg {
            ServiceWorkerScriptMsg::CommonWorker(WorkerScriptMsg::Common(common_msg)) => {
                self.upcast::<WorkerGlobalScope>()
                    .process_event(common_msg, cx);
                return;
            },
            ServiceWorkerScriptMsg::WakeUp => return,
            other => {
                if self.worker_type == WorkerType::Module &&
                    (self.is_module_evaluation_pending() ||
                        !self.upcast::<WorkerGlobalScope>().is_execution_ready())
                {
                    self.pending_script_messages.borrow_mut().push(other);
                    return;
                }
                self.dispatch_script_event(other, cx);
            },
        }
    }

    fn dispatch_script_event(&self, msg: ServiceWorkerScriptMsg, cx: &mut JSContext) {
        match msg {
            ServiceWorkerScriptMsg::CommonWorker(WorkerScriptMsg::DOMMessage(msg)) => {
                let scope = self.upcast::<WorkerGlobalScope>();
                let target = self.upcast();

                let mut realm = enter_auto_realm(cx, scope);
                let cx = &mut realm.current_realm();

                rooted!(&in(cx) let mut message = UndefinedValue());
                let client = Client::new(
                    cx,
                    scope.upcast(),
                    self.swmanager_sender.clone(),
                    self.scope_url.clone(),
                    FrameType::None,
                    self.worker_id,
                    msg.pipeline_id,
                    format!("{}", msg.pipeline_id).into(),
                    // The source of a message to a service worker is a
                    // window client in every case modelled today.
                    ClientType::Window,
                );
                if let Ok(ports) =
                    structuredclone::read(cx, scope.upcast(), *msg.data, message.handle_mut())
                {
                    ExtendableMessageEvent::dispatch_jsval(
                        cx,
                        target,
                        scope.upcast(),
                        message.handle(),
                        msg.origin.ascii_serialization().into(),
                        Some(&ClientOrServiceWorkerOrMessagePort::Client(client)),
                        ports,
                    );
                } else {
                    ExtendableMessageEvent::dispatch_error(cx, target, scope.upcast());
                }
            },
            ServiceWorkerScriptMsg::CommonWorker(WorkerScriptMsg::Common(msg)) => {
                self.upcast::<WorkerGlobalScope>().process_event(msg, cx);
            },
            ServiceWorkerScriptMsg::Response(mediator) => {
                self.handle_fetch_request(cx, mediator);
            },
            ServiceWorkerScriptMsg::ServiceWorkerUpdateFound(registration_id) => {
                self.upcast::<GlobalScope>()
                    .fire_update_found(cx, registration_id);
            },
            ServiceWorkerScriptMsg::WakeUp => {},
            ServiceWorkerScriptMsg::SetNetworkOnlineState(online) => {
                self.upcast::<WorkerGlobalScope>()
                    .set_network_online_state(online);
            },
            ServiceWorkerScriptMsg::InstallEvent => {
                self.dispatch_install_event(cx);
            },
            ServiceWorkerScriptMsg::ActivateEvent => {
                self.dispatch_activate_event(cx);
            },
        }
    }

    /// Step 10.3.1 of <https://www.w3.org/TR/service-workers/#install>
    fn dispatch_install_event(&self, cx: &mut JSContext) {
        // Step 10.3.1.1. Let e be the result of creating an event with InstallEvent.
        // Step 10.3.1.2. Initialize e’s type attribute to install.
        let event = InstallEvent::new(
            cx,
            self,
            atom!("install"),
            EventBubbles::DoesNotBubble,
            EventCancelable::NotCancelable,
        );
        // Step 10.3.1.3. Dispatch e at installingWorker’s global object.
        event.upcast::<Event>().dispatch(cx, self.upcast(), false);
        // Step 10.3.1.4. WaitForAsynchronousExtensions: Run the following substeps in parallel:
        // TODO
    }

    /// Step 10.1.1 of <https://w3c.github.io/ServiceWorker/#activate>
    fn dispatch_activate_event(&self, cx: &mut JSContext) {
        // Step 10.1.1.1. Let e be the result of creating an event with ExtendableEvent.
        // Step 10.1.1.2. Initialize e’s type attribute to activate.
        let event = ExtendableEvent::new(cx, self, atom!("activate"), false, false);
        // Step 10.1.1.3. Dispatch e at activeWorker’s global object.
        event.upcast::<Event>().dispatch(cx, self.upcast(), false);
        // Step 10.1.1.4. WaitForAsynchronousExtensions: Wait, in parallel, until e is not active.
        // TODO
    }

    /// <https://w3c.github.io/ServiceWorker/#handle-fetch>: dispatch a
    /// FetchEvent for a load offered by the networking layer, and reply
    /// through the mediator with the worker-provided response, if any.
    fn handle_fetch_request(&self, cx: &mut JSContext, mediator: CustomResponseMediator) {
        let global = self.upcast::<GlobalScope>();
        let CustomResponseMediator {
            response_chan,
            load_url,
            method,
            headers,
            body,
            referrer,
            referrer_policy,
        } = mediator;
        let Ok(url_claim) = UrlWithBlobClaim::for_url(load_url) else {
            let _ = response_chan.send(None);
            return;
        };
        // Keep the referrer, referrer policy, cache mode, request mode,
        // destination, headers, and integrity metadata faithful on
        // `FetchEvent.request`, so inspection and `fetch(event.request)`
        // preserve request semantics.
        let request_mode = request_mode_from_headers(&headers);
        let destination = destination_from_headers(&headers);
        let cache_mode = cache_mode_from_headers(&headers);
        let is_navigation = request_mode == RequestMode::Navigate ||
            matches!(destination, Destination::Document | Destination::IFrame);
        let same_origin_referrer = match &referrer {
            Referrer::ReferrerUrl(url) | Referrer::Client(url) => {
                url.origin() == self.scope_url.origin()
            },
            Referrer::NoReferrer => false,
        };
        let mut builder = RequestBuilder::new(global.webview_id(), url_claim, referrer);
        builder.method = method;
        builder.headers = headers.clone();
        builder.referrer_policy = referrer_policy;
        builder.cache_mode = cache_mode;
        builder.mode = request_mode;
        builder.destination = destination;
        builder.credentials_mode = if is_navigation {
            CredentialsMode::Include
        } else {
            CredentialsMode::CredentialsSameOrigin
        };
        if let Some(integrity) = headers
            .get("x-request-integrity")
            .and_then(|v| v.to_str().ok())
        {
            builder.integrity_metadata = integrity.to_owned();
        }
        builder.pipeline_id = Some(global.pipeline_id());

        let request = Request::from_net_request(cx, global, None, builder.build(), None);
        let dom_headers = request.Headers(cx);
        dom_headers.set_headers(headers);
        dom_headers.set_guard(Guard::Immutable);
        if let Some(body) = body {
            if request.set_body_bytes(cx, body).is_err() {
                let _ = response_chan.send(None);
                return;
            }
        }

        let stable_client_id = format!("{}", global.pipeline_id());
        let (client_id, resulting_client_id) = if is_navigation {
            let initiating = if same_origin_referrer {
                DOMString::from(stable_client_id)
            } else {
                DOMString::new()
            };
            (initiating, DOMString::from(Uuid::new_v4().to_string()))
        } else {
            (DOMString::from(stable_client_id), DOMString::new())
        };

        let handled = Promise::new(cx, global);
        let event = FetchEvent::new(
            cx,
            self,
            request,
            client_id,
            resulting_client_id,
            DOMString::new(),
            Some(handled.to_traced()),
        );
        event.set_accepting_respond_with(true);
        event.upcast::<Event>().dispatch(cx, self.upcast(), false);
        event.set_accepting_respond_with(false);

        let Some(promise) = event.take_respond_with_promise() else {
            // The worker did not call respondWith: settle `handled` and fall
            // through to network.
            let mut realm = enter_auto_realm(cx, global);
            let cx = &mut realm.current_realm();
            if event.upcast::<Event>().DefaultPrevented() {
                handled.reject_error(
                    cx,
                    Error::Type(c"FetchEvent was canceled without respondWith".to_owned()),
                );
            } else {
                handled.resolve_native(cx, &());
            }
            let _ = response_chan.send(None);
            return;
        };
        let reject_response_chan = response_chan.clone();
        let resolve_handled = TrustedPromise::new(&handled);
        let reject_handled = TrustedPromise::new(&handled);
        let promise = promise.root(cx);
        let handler = PromiseNativeHandler::new(
            cx,
            global,
            Some(Box::new(FetchEventResolveHandler {
                response_chan: RefCell::new(Some(response_chan)),
                handled: RefCell::new(Some(resolve_handled)),
            })),
            Some(Box::new(FetchEventRejectHandler {
                response_chan: reject_response_chan,
                handled: RefCell::new(Some(reject_handled)),
            })),
        );
        let mut realm = enter_auto_realm(cx, global);
        promise.append_native_handler(&mut realm.current_realm(), &handler);
    }

    pub(crate) fn event_loop_sender(&self) -> ScriptEventLoopSender {
        ScriptEventLoopSender::ServiceWorker(self.own_sender.clone())
    }

    pub(crate) fn scope_url(&self) -> ServoUrl {
        self.scope_url.clone()
    }

    pub(crate) fn image_cache(&self) -> Arc<dyn ImageCache> {
        self.image_cache.clone()
    }
}

#[expect(unsafe_code)]
unsafe extern "C" fn interrupt_callback(cx: *mut RawJSContext) -> bool {
    // SAFETY: it is safe to construct a JSContext from engine hook.
    let mut cx = unsafe { JSContext::from_ptr(std::ptr::NonNull::new(cx).unwrap()) };
    let mut realm = CurrentRealm::assert(&mut cx);

    let global = GlobalScope::from_current_realm(&mut realm);
    let worker =
        DomRoot::downcast::<WorkerGlobalScope>(global).expect("global is not a worker scope");
    assert!(worker.is::<ServiceWorkerGlobalScope>());

    // A false response causes the script to terminate
    !worker.is_closing()
}

impl ServiceWorkerGlobalScopeMethods<crate::DomTypeHolder> for ServiceWorkerGlobalScope {
    // https://w3c.github.io/ServiceWorker/#dom-serviceworkerglobalscope-onmessage
    event_handler!(fetch, GetOnfetch, SetOnfetch);

    event_handler!(message, GetOnmessage, SetOnmessage);

    // https://w3c.github.io/ServiceWorker/#dom-serviceworkerglobalscope-onmessageerror
    event_handler!(messageerror, GetOnmessageerror, SetOnmessageerror);

    /// <https://w3c.github.io/ServiceWorker/#dom-serviceworkerglobalscope-clients>
    fn Clients(&self, cx: &mut JSContext) -> DomRoot<Clients> {
        self.clients.or_init(|| {
            Clients::new(
                cx,
                self.upcast::<GlobalScope>(),
                self.swmanager_sender.clone(),
                self.worker_id,
            )
        })
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-serviceworkerglobalscope-registration>
    fn Registration(&self, cx: &mut JSContext) -> DomRoot<ServiceWorkerRegistration> {
        // > The registration getter steps are to return the result of
        // > getting the service worker registration object representing
        // > this’s service worker’s containing service worker registration
        // > in this’s relevant settings object.
        let scope_url = self.scope_url();
        self.upcast::<GlobalScope>().get_serviceworker_registration(
            cx,
            &scope_url, // Pass in dummy value as `script_url` which is actually unused
            &scope_url,
            self.registration_id,
            None,
            None,
            None,
        )
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-serviceworkerglobalscope-skipwaiting>
    fn SkipWaiting(&self, cx: &mut JSContext) -> RootedPromise {
        // Step 1: Let promise be a new promise.
        let global = self.upcast::<GlobalScope>();
        let promise = Promise::new(cx, global);
        // Step 2: Run the following steps in parallel: set this service
        // worker's skip waiting flag and invoke Try Activate (both handled
        // by the service worker manager).
        if self
            .swmanager_sender
            .send(ServiceWorkerMsg::SkipWaiting(self.worker_id))
            .is_err()
        {
            warn!("Failed to send SkipWaiting to the service worker manager.");
        }
        // Step 3: Resolve promise with undefined.
        promise.resolve_native(cx, &());
        promise
    }

    /// <https://cookiestore.spec.whatwg.org/#ServiceWorkerGlobalScope>
    fn CookieStore(&self, cx: &mut JSContext) -> DomRoot<CookieStore> {
        self.cookie_store
            .or_init(|| CookieStore::new(cx, self.upcast::<GlobalScope>()))
    }

    // https://cookiestore.spec.whatwg.org/#dom-serviceworkerglobalscope-oncookiechange
    event_handler!(cookiechange, GetOncookiechange, SetOncookiechange);

    // https://www.w3.org/TR/service-workers/#dom-serviceworkerglobalscope-oninstall
    event_handler!(install, GetOninstall, SetOninstall);

    // https://www.w3.org/TR/service-workers/#dom-serviceworkerglobalscope-onactivate
    event_handler!(activate, GetOnactivate, SetOnactivate);
}

impl HasOrigin for ServiceWorkerGlobalScope {
    fn origin(&self) -> MutableOrigin {
        self.upcast::<WorkerGlobalScope>().origin()
    }
}

struct PendingFetchResponse {
    response_chan: GenericCallback<Option<CustomResponse>>,
    headers: http::HeaderMap,
    raw_status: (http::StatusCode, String),
    /// Referrer metadata of the response the worker produced, forwarded to
    /// the networking layer so a document loaded through a worker keeps
    /// `document.referrer` (e.g. after a redirect the worker followed).
    referrer: Option<ServoUrl>,
    referrer_policy: ReferrerPolicy,
    handled: Option<TrustedPromise>,
}

impl PendingFetchResponse {
    fn send(self, cx: &mut JSContext, body: Vec<u8>) {
        let _ = self.response_chan.send(Some(
            CustomResponse::new(self.headers, self.raw_status, body)
                .with_referrer(self.referrer, self.referrer_policy),
        ));
        if let Some(handled) = self.handled {
            let promise = handled.root(cx);
            let global = promise.global();
            let mut realm = enter_auto_realm(cx, &*global);
            promise.resolve_native(&mut realm.current_realm(), &());
        }
    }

    fn fail(self, cx: &mut JSContext) {
        let _ = self.response_chan.send(None);
        if let Some(handled) = self.handled {
            let promise = handled.root(cx);
            let global = promise.global();
            let mut realm = enter_auto_realm(cx, &*global);
            promise.reject_error(
                &mut realm.current_realm(),
                Error::Type(c"Failed to read response body for FetchEvent".to_owned()),
            );
        }
    }
}

/// Settles a `respondWith` promise into a [`CustomResponse`] for the
/// networking layer, reading the response body to completion.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct FetchEventResolveHandler {
    #[no_trace]
    response_chan: RefCell<Option<GenericCallback<Option<CustomResponse>>>>,
    #[ignore_malloc_size_of = "TrustedPromise"]
    handled: RefCell<Option<TrustedPromise>>,
}

impl Callback for FetchEventResolveHandler {
    fn callback(&self, cx: &mut CurrentRealm, value: HandleValue) {
        let Some(response_chan) = self.response_chan.take() else {
            return;
        };
        let handled = self.handled.take();
        let reject_invalid = |cx: &mut CurrentRealm, handled: Option<TrustedPromise>| {
            if let Some(handled) = handled {
                handled.root(cx).reject_error(
                    cx,
                    Error::Type(c"Invalid response passed to FetchEvent.respondWith".to_owned()),
                );
            }
        };
        let Ok(response) = root_from_handlevalue::<Response>(cx, value) else {
            let _ = response_chan.send(None);
            reject_invalid(cx, handled);
            return;
        };
        let Ok((snapshot, cloned_body, _opaque_body)) = response.for_cache(cx) else {
            let _ = response_chan.send(None);
            reject_invalid(cx, handled);
            return;
        };
        // A status that is not a valid HTTP code (0, for `Response.error()`) cannot
        // become a synthetic response; treat it like a rejected promise and let the
        // load fall through to the network, instead of taking the process down.
        let Some(status) = snapshot.status.try_code() else {
            let _ = response_chan.send(None);
            reject_invalid(cx, handled);
            return;
        };
        let pending = PendingFetchResponse {
            response_chan,
            headers: snapshot.headers,
            raw_status: (
                status,
                String::from_utf8_lossy(snapshot.status.message()).into_owned(),
            ),
            referrer: snapshot.referrer.clone(),
            referrer_policy: snapshot.referrer_policy,
            handled,
        };
        let Some(stream) = cloned_body else {
            pending.send(cx, Vec::new());
            return;
        };
        let Ok(reader) = stream.acquire_default_reader(cx) else {
            pending.fail(cx);
            return;
        };
        let pending = Rc::new(Cell::new(Some(pending)));
        let pending_on_error = Rc::clone(&pending);
        reader.read_all_bytes(
            cx,
            Rc::new(move |cx, bytes| {
                if let Some(pending) = pending.take() {
                    pending.send(cx, bytes);
                }
            }),
            Rc::new(move |cx, _reason| {
                if let Some(pending) = pending_on_error.take() {
                    pending.fail(cx);
                }
            }),
        );
    }
}

/// Reports a rejected `respondWith` promise as "not handled", so the load
/// falls through to the network.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct FetchEventRejectHandler {
    #[no_trace]
    response_chan: GenericCallback<Option<CustomResponse>>,
    #[ignore_malloc_size_of = "TrustedPromise"]
    handled: RefCell<Option<TrustedPromise>>,
}

impl Callback for FetchEventRejectHandler {
    fn callback(&self, cx: &mut CurrentRealm, _reason: HandleValue) {
        let _ = self.response_chan.send(None);
        if let Some(handled) = self.handled.take() {
            handled.root(cx).reject_error(
                cx,
                Error::Type(c"FetchEvent.respondWith promise rejected".to_owned()),
            );
        }
    }
}
