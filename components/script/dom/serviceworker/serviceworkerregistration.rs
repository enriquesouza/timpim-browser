/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use net_traits::request::Referrer;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::NavigatorBinding::NavigatorMethods;
use script_bindings::codegen::GenericBindings::WindowBinding::WindowMethods;
use script_bindings::reflector::reflect_dom_object;
use servo_base::id::{ServiceWorkerRegistrationId, WorkerId};
use servo_constellation_traits::{
    ScopeThings, ServiceWorkerScriptSource, WorkerScriptLoadOrigin, WorkerType,
};
use servo_url::ServoUrl;
use uuid::Uuid;

use crate::dom::RootedPromise;
use crate::dom::bindings::codegen::Bindings::ServiceWorkerRegistrationBinding::{
    ServiceWorkerRegistrationMethods, ServiceWorkerUpdateViaCache,
};
use crate::dom::bindings::error::Error;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::{ByteString, USVString};
use crate::dom::cookiestoremanager::CookieStoreManager;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::navigationpreloadmanager::NavigationPreloadManager;
use crate::dom::promise::Promise;
use crate::dom::serviceworker::ServiceWorker;
use crate::dom::window::Window;
use crate::dom::workerglobalscope::prepare_workerscope_init;

#[dom_struct]
pub(crate) struct ServiceWorkerRegistration {
    eventtarget: EventTarget,
    active: MutNullableDom<ServiceWorker>,
    installing: MutNullableDom<ServiceWorker>,
    waiting: MutNullableDom<ServiceWorker>,
    navigation_preload: MutNullableDom<NavigationPreloadManager>,
    // Each ServiceWorkerRegistration has an associated CookieStoreManager object.
    // https://cookiestore.spec.whatwg.org/#dom-serviceworkerregistration-cookies
    cookie_manager: MutNullableDom<CookieStoreManager>,
    #[no_trace]
    scope: ServoUrl,
    /// The script URL this registration was created (or last updated)
    /// with, so `update()` can run even when no worker object exists
    /// yet (e.g. a registration restored from disk).
    #[no_trace]
    script_url: DomRefCell<ServoUrl>,
    /// <https://w3c.github.io/ServiceWorker/#service-worker-registration-navigation-preload-enabled>
    navigation_preload_enabled: Cell<bool>,
    /// <https://w3c.github.io/ServiceWorker/#service-worker-registration-navigation-preload-header-value>
    navigation_preload_header_value: DomRefCell<ByteString>,
    update_via_cache: ServiceWorkerUpdateViaCache,
    uninstalling: Cell<bool>,
    #[no_trace]
    registration_id: ServiceWorkerRegistrationId,
}

impl ServiceWorkerRegistration {
    fn new_inherited(
        scope: ServoUrl,
        script_url: ServoUrl,
        registration_id: ServiceWorkerRegistrationId,
    ) -> ServiceWorkerRegistration {
        ServiceWorkerRegistration {
            eventtarget: EventTarget::new_inherited(),
            active: MutNullableDom::new(None),
            installing: MutNullableDom::new(None),
            waiting: MutNullableDom::new(None),
            navigation_preload: MutNullableDom::new(None),
            cookie_manager: MutNullableDom::new(None),
            scope,
            script_url: DomRefCell::new(script_url),
            // https://w3c.github.io/ServiceWorker/#service-worker-registration-navigation-preload-enabled
            // A service worker registration has an associated navigation preload enabled,
            // which is a boolean. It is initially set to false.
            navigation_preload_enabled: Cell::new(false),
            // https://w3c.github.io/ServiceWorker/#service-worker-registration-navigation-preload-header-value
            // A service worker registration has an associated navigation preload header value,
            // which is a byte sequence. It is initially set to `true`.
            navigation_preload_header_value: DomRefCell::new(ByteString::new(b"true".to_vec())),
            update_via_cache: ServiceWorkerUpdateViaCache::Imports,
            uninstalling: Cell::new(false),
            registration_id,
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        scope: ServoUrl,
        script_url: ServoUrl,
        registration_id: ServiceWorkerRegistrationId,
    ) -> DomRoot<ServiceWorkerRegistration> {
        reflect_dom_object(
            cx,
            Box::new(ServiceWorkerRegistration::new_inherited(
                scope,
                script_url,
                registration_id,
            )),
            global,
        )
    }

    pub(crate) fn script_url(&self) -> ServoUrl {
        self.script_url.borrow().clone()
    }

    pub(crate) fn set_script_url(&self, script_url: ServoUrl) {
        *self.script_url.borrow_mut() = script_url;
    }

    /// <https://cookiestore.spec.whatwg.org/#subscribe>
    pub(crate) fn scope_url(&self) -> &ServoUrl {
        // Let url be registration's scope URL.
        &self.scope
    }

    /// Does this registration have an active worker?
    pub(crate) fn is_active(&self) -> bool {
        self.active.get().is_some()
    }

    pub(crate) fn set_active(&self, worker: &ServiceWorker) {
        self.active.set(Some(worker));
    }

    /// Set the installing/waiting/active slots from a registration snapshot.
    pub(crate) fn update_workers(
        &self,
        installing: Option<&ServiceWorker>,
        waiting: Option<&ServiceWorker>,
        active: Option<&ServiceWorker>,
    ) {
        self.installing.set(installing);
        self.waiting.set(waiting);
        self.active.set(active);
    }

    /// Clear any slot currently holding the given worker.
    pub(crate) fn clear_worker(&self, worker_id: servo_base::id::ServiceWorkerId) {
        if self
            .installing
            .get()
            .is_some_and(|worker| worker.worker_id() == worker_id)
        {
            self.installing.set(None);
        }
        if self
            .waiting
            .get()
            .is_some_and(|worker| worker.worker_id() == worker_id)
        {
            self.waiting.set(None);
        }
        if self
            .active
            .get()
            .is_some_and(|worker| worker.worker_id() == worker_id)
        {
            self.active.set(None);
        }
    }

    pub(crate) fn get_navigation_preload_header_value(&self) -> ByteString {
        self.navigation_preload_header_value.borrow().clone()
    }

    pub(crate) fn set_navigation_preload_header_value(&self, value: ByteString) {
        let mut header_value = self.navigation_preload_header_value.borrow_mut();
        *header_value = value;
    }

    pub(crate) fn get_navigation_preload_enabled(&self) -> bool {
        self.navigation_preload_enabled.get()
    }

    pub(crate) fn set_navigation_preload_enabled(&self, flag: bool) {
        self.navigation_preload_enabled.set(flag)
    }

    pub(crate) fn create_scope_things(
        global: &GlobalScope,
        script_url: ServoUrl,
    ) -> Option<ScopeThings> {
        let worker_load_origin = WorkerScriptLoadOrigin {
            referrer_url: match global.get_referrer() {
                Referrer::Client(url) => Some(url),
                Referrer::ReferrerUrl(url) => Some(url),
                _ => None,
            },
            referrer_policy: global.get_referrer_policy(),
            pipeline_id: global.pipeline_id(),
        };

        #[cfg(feature = "webgl")]
        let webgl_chan = global.webgl_chan();
        let worker_id = WorkerId(Uuid::new_v4());
        #[cfg(feature = "devtools")]
        let devtools_chan = global.devtools_chan().cloned();
        let init = prepare_workerscope_init(
            global,
            global.is_secure_context(),
            global.origin().immutable().clone(),
            #[cfg(feature = "devtools")]
            None,
            Some(worker_id),
            #[cfg(feature = "webgl")]
            webgl_chan,
        );
        let browsing_context_id = global.browsing_context_id();
        let webview_id = global.webview_id()?;
        Some(ScopeThings {
            script_url,
            // Register replaces this with options.type; update is normalized
            // by the manager from the registration's persisted worker type.
            worker_type: WorkerType::Classic,
            init,
            worker_load_origin,
            #[cfg(feature = "devtools")]
            devtools_chan,
            #[cfg(feature = "devtools")]
            worker_id,
            browsing_context_id,
            webview_id,
            // The manager may upgrade this to `FromStored` when it holds a
            // persisted copy for a restored registration; fetching stays
            // the default so current behaviour is unchanged.
            script_source: ServiceWorkerScriptSource::Fetch,
        })
    }

    /// Reflect a worker state change in the installing/waiting/active slots.
    pub(crate) fn note_worker_state(
        &self,
        worker: &ServiceWorker,
        state: &servo_constellation_traits::ServiceWorkerState,
    ) {
        use servo_constellation_traits::ServiceWorkerState as State;
        let is_worker = |slot: &MutNullableDom<ServiceWorker>| {
            slot.get()
                .is_some_and(|current| current.worker_id() == worker.worker_id())
        };
        match state {
            State::Parsed => {},
            State::Installing => self.installing.set(Some(worker)),
            State::Installed => {
                if is_worker(&self.installing) {
                    self.installing.set(None);
                }
                self.waiting.set(Some(worker));
            },
            State::Activating | State::Activated => {
                if is_worker(&self.installing) {
                    self.installing.set(None);
                }
                if is_worker(&self.waiting) {
                    self.waiting.set(None);
                }
                self.active.set(Some(worker));
            },
            State::Redundant => self.clear_worker(worker.worker_id()),
        }
    }

    /// <https://w3c.github.io/ServiceWorker/#get-newest-worker-algorithm>
    pub(crate) fn get_newest_worker(&self) -> Option<DomRoot<ServiceWorker>> {
        self.installing
            .get()
            .or_else(|| self.waiting.get())
            .or_else(|| self.active.get())
    }
}

pub(crate) fn longest_prefix_match(stored_scope: &ServoUrl, potential_match: &ServoUrl) -> bool {
    if stored_scope.origin() != potential_match.origin() {
        return false;
    }
    let scope_chars = stored_scope.path().chars();
    let matching_chars = potential_match.path().chars();
    if scope_chars.count() > matching_chars.count() {
        return false;
    }

    stored_scope
        .path()
        .chars()
        .zip(potential_match.path().chars())
        .all(|(scope, matched)| scope == matched)
}

impl ServiceWorkerRegistrationMethods<crate::DomTypeHolder> for ServiceWorkerRegistration {
    /// <https://w3c.github.io/ServiceWorker/#service-worker-registration-installing-attribute>
    fn GetInstalling(&self) -> Option<DomRoot<ServiceWorker>> {
        self.installing.get()
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-serviceworkerregistration-update>
    fn Update(&self, cx: &mut JSContext) -> RootedPromise {
        // Let promise be a new promise.
        let promise = Promise::new(cx, &self.global());

        // If registration’s uninstalling flag is set, reject promise
        // with a TypeError and abort these steps.
        // Note: nothing sets the flag yet, so this preserves current
        // behaviour while wiring the check for when it does.
        if self.uninstalling.get() {
            promise.reject_error(cx, Error::Type(c"Registration is uninstalling".to_owned()));
            return promise;
        }

        let global = self.global();
        let Some(window) = global.downcast::<Window>() else {
            // Like `unregister()`, only Window clients are wired up
            // today; workers reject instead of silently succeeding.
            promise.reject_error(
                cx,
                Error::Type(c"Failed to update a ServiceWorker".to_owned()),
            );
            return promise;
        };
        let service_worker_container = window.Navigator(cx).ServiceWorker(cx);

        let Some(storage_key) = global.obtain_storage_key() else {
            promise.reject_error(
                cx,
                Error::Type(c"Failed to obtain a storage key".to_owned()),
            );
            return promise;
        };

        // The newest worker (if any) carries the current script url;
        // fall back to the one stored with the registration so a
        // registration restored from disk (no worker yet) can still
        // be updated.
        let script_url = self
            .get_newest_worker()
            .map(|worker| worker.get_script_url())
            .unwrap_or_else(|| self.script_url());

        // Let job be the result of running Create Job with update,
        // and invoke Schedule Job with job.
        // Note: done in the container.
        service_worker_container.create_and_schedule_update_job(
            cx,
            storage_key,
            self.scope.clone(),
            script_url,
            &promise,
        );

        // Return promise.
        promise
    }

    // <https://w3c.github.io/ServiceWorker/#dom-serviceworkerregistration-onupdatefound>
    event_handler!(updatefound, GetOnupdatefound, SetOnupdatefound);

    /// <https://w3c.github.io/ServiceWorker/#dom-serviceworkerregistration-unregister>
    fn Unregister(&self, cx: &mut JSContext) -> RootedPromise {
        // Step 1: Let registration be the service worker registration.
        // Note: `self` is the registration.

        // Step 2: Let promise be a new promise.
        let promise = Promise::new(cx, &self.global());

        let Some(worker) = self.get_newest_worker() else {
            promise.resolve_native(cx, &true);
            return promise;
        };

        let global = self.global();
        let Some(window) = global.downcast::<Window>() else {
            // Worker navigator does not have a service woker container yet.
            promise.resolve_native(cx, &false);
            return promise;
        };
        let service_worker_container = window.Navigator(cx).ServiceWorker(cx);

        // Step 3: Let job be the result of running Create Job with unregister,
        // registration’s storage key, registration’s scope url, null, promise,
        // and this’s relevant settings object.
        // Step 4: Invoke Schedule Job with job.
        // Note: done in the container.
        let Some(storage_key) = global.obtain_storage_key() else {
            promise.reject_error(
                cx,
                Error::Type(c"Failed to obtain a storage key".to_owned()),
            );
            return promise;
        };
        service_worker_container.create_and_schedule_unregister_job(
            cx,
            storage_key,
            self.scope.clone(),
            worker.get_script_url(),
            &promise,
        );

        // Set all workers to none.
        // Note: not clear where the spec does this.
        self.installing.set(None);
        self.waiting.set(None);
        self.active.set(None);

        // Step 5: Return promise.
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#service-worker-registration-active-attribute>
    fn GetActive(&self) -> Option<DomRoot<ServiceWorker>> {
        self.active.get()
    }

    /// <https://w3c.github.io/ServiceWorker/#service-worker-registration-waiting-attribute>
    fn GetWaiting(&self) -> Option<DomRoot<ServiceWorker>> {
        self.waiting.get()
    }

    /// <https://w3c.github.io/ServiceWorker/#service-worker-registration-scope-attribute>
    fn Scope(&self) -> USVString {
        USVString(self.scope.as_str().to_owned())
    }

    /// <https://w3c.github.io/ServiceWorker/#service-worker-registration-updateviacache>
    fn UpdateViaCache(&self) -> ServiceWorkerUpdateViaCache {
        self.update_via_cache
    }

    /// <https://w3c.github.io/ServiceWorker/#service-worker-registration-navigationpreload>
    fn NavigationPreload(&self, cx: &mut JSContext) -> DomRoot<NavigationPreloadManager> {
        self.navigation_preload
            .or_init(|| NavigationPreloadManager::new(cx, &self.global(), self))
    }

    /// <https://cookiestore.spec.whatwg.org/#dom-serviceworkerregistration-cookies>
    fn Cookies(&self, cx: &mut JSContext) -> DomRoot<CookieStoreManager> {
        // The cookies getter steps are to return this's associated
        // CookieStoreManager object.
        self.cookie_manager
            .or_init(|| CookieStoreManager::new(cx, &self.global(), self))
    }
}
