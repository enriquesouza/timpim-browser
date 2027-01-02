/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
use dom_struct::dom_struct;
use embedder_traits::{
    CredentialMediationRequirement as EmbedderMediation, EmbedderMsg, LoginFormSubmission,
};
use js::context::JSContext;
use js::realm::CurrentRealm;
use script_bindings::codegen::GenericBindings::CredentialsContainerBinding::{
    CredentialCreationOptions, CredentialMediationRequirement, CredentialRequestOptions,
};
use script_bindings::codegen::GenericBindings::WindowBinding::WindowMethods;
use script_bindings::error::{Error, Fallible};
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::str::USVString;
use servo_url::ServoUrl;

use crate::dom::bindings::codegen::Bindings::CredentialsContainerBinding::CredentialsContainerMethods;
use crate::dom::bindings::codegen::Bindings::PasswordCredentialBinding::GenericBindings::PasswordCredentialInit;
use crate::dom::bindings::codegen::DomTypeHolder::DomTypeHolder;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::credentialmanagement::credential::Credential;
use crate::dom::credentialmanagement::passwordcredential::PasswordCredential;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise};
use crate::routed_promise::{RoutedPromiseListener, callback_promise};

#[dom_struct]
pub(crate) struct CredentialsContainer {
    reflector_: Reflector,
}

impl CredentialsContainer {
    pub(crate) fn new_inherited() -> CredentialsContainer {
        CredentialsContainer {
            reflector_: Reflector::new(),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<CredentialsContainer> {
        reflect_dom_object(cx, Box::new(CredentialsContainer::new_inherited()), global)
    }

    /// <https://www.w3.org/TR/credential-management-1/#abstract-opdef-request-a-credential>
    fn request_credential(
        &self,
        cx: &mut CurrentRealm,
        options: &CredentialRequestOptions<DomTypeHolder>,
    ) -> Fallible<RootedPromise> {
        // Step 1. Let settings be the current settings object.
        let global = GlobalScope::from_current_realm(cx);
        // Step 2. Assert: settings is a secure context.
        assert!(global.is_secure_context());
        // Step 3. Let document be settings’s relevant global object's associated Document.
        let document = global.as_window().Document();

        let promise = Promise::new_in_realm(cx);
        // Step 4. If document is not fully active, then return a promise rejected with an "InvalidStateError" DOMException.
        if !document.is_fully_active() {
            promise.reject_error(cx, Error::InvalidState(None));
            return Ok(promise);
        }
        // Step 5. If options.signal is aborted, then return a promise rejected with options.signal’s abort reason.
        if options.signal.as_ref().is_some_and(|s| s.aborted()) {
            promise.reject_error(cx, Error::Abort(None));
            return Ok(promise);
        }
        // Password credentials are the only credential type this user agent can hand
        // back, and only while the password manager is enabled. With nothing to give,
        // the request resolves to null.
        if !options.password || !servo_config::pref!(password_manager_enabled) {
            promise.resolve_native(cx, &None::<DomRoot<PasswordCredential>>);
            return Ok(promise);
        }
        let mediation = match options.mediation {
            CredentialMediationRequirement::Silent => EmbedderMediation::Silent,
            CredentialMediationRequirement::Optional => EmbedderMediation::Optional,
            CredentialMediationRequirement::Conditional => EmbedderMediation::Conditional,
            CredentialMediationRequirement::Required => EmbedderMediation::Required,
        };
        let origin = document.url().origin().ascii_serialization().into_owned();
        let callback = callback_promise(
            &promise,
            self,
            global.task_manager().user_interaction_task_source(),
        );
        document.send_to_embedder(EmbedderMsg::RequestPasswordCredential(
            document.webview_id(),
            origin,
            mediation,
            callback,
        ));
        Ok(promise)
    }

    /// <https://www.w3.org/TR/credential-management-1/#abstract-opdef-store-a-credential>
    fn store_credential(
        &self,
        cx: &mut CurrentRealm,
        credential: &Credential,
    ) -> Fallible<RootedPromise> {
        // Step 1. Let settings be the current settings object.
        let global = GlobalScope::from_current_realm(cx);
        // Step 2. Assert: settings is a secure context.
        assert!(global.is_secure_context());

        let promise = Promise::new_in_realm(cx);
        // Step 3. If settings’s relevant global object's associated Document is not fully active, then return a promise rejected with an "InvalidStateError" DOMException.
        let document = global.as_window().Document();
        if !document.is_fully_active() {
            promise.reject_error(cx, Error::InvalidState(None));
            return Ok(promise);
        }
        // Only password credentials can be stored; storing any other type is a no-op.
        // A password credential may only be stored for its own origin, so the origin
        // the page supplied for it must serialize to the document's origin.
        if servo_config::pref!(password_manager_enabled) &&
            let Some(password_credential) = credential.downcast::<PasswordCredential>()
        {
            let origin = document.url().origin().ascii_serialization().into_owned();
            let credential_origin = ServoUrl::parse(password_credential.origin())
                .map(|url| url.origin().ascii_serialization().into_owned())
                .unwrap_or_default();
            if credential_origin == origin {
                document.send_to_embedder(EmbedderMsg::StorePasswordCredential(
                    document.webview_id(),
                    LoginFormSubmission {
                        origin,
                        username: password_credential.upcast::<Credential>().id().to_owned(),
                        password: password_credential.password().to_owned(),
                    },
                ));
            }
        }
        promise.resolve_native(cx, &());
        Ok(promise)
    }

    /// <https://www.w3.org/TR/credential-management-1/#abstract-opdef-create-a-credential>
    fn create_credential(
        &self,
        cx: &mut CurrentRealm,
        options: &CredentialCreationOptions<DomTypeHolder>,
    ) -> Fallible<RootedPromise> {
        // Step 1. Let settings be the current settings object.
        let global = GlobalScope::from_current_realm(cx);
        // Step 2. Assert: settings is a secure context.
        assert!(global.is_secure_context());
        // Step 3. Let global be settings’ global object.
        // Step 4. Let document be the relevant global object’s associated Document.
        let document = global.as_window().Document();

        let promise = Promise::new_in_realm(cx);
        // Step 5. If document is not fully active, then return a promise rejected with an "InvalidStateError" DOMException.
        if !document.is_fully_active() {
            promise.reject_error(cx, Error::InvalidState(None));
            return Ok(promise);
        }
        // Step 6. If options.signal is aborted, then return a promise rejected with options.signal’s abort reason.
        if options.signal.as_ref().is_some_and(|s| s.aborted()) {
            promise.reject_error(
                cx,
                Error::Abort(Some("The operation was aborted.".to_owned())),
            );
            return Ok(promise);
        }
        // Creating a PasswordCredential from dictionary data or an HTMLFormElement
        // builds the credential object without storing it.
        if let Some(password_init) = &options.password {
            let result = match password_init {
                PasswordCredentialInit::PasswordCredentialData(data) => {
                    PasswordCredential::from_data(cx, global.as_window(), None, data)
                },
                PasswordCredentialInit::HTMLFormElement(form) => {
                    PasswordCredential::from_form(cx, global.as_window(), None, form)
                },
            };
            match result {
                Ok(credential) => promise.resolve_native(cx, &Some(credential)),
                Err(error) => promise.reject_error(cx, error),
            }
            return Ok(promise);
        }
        promise.reject_error(cx, Error::NotSupported(None));
        Ok(promise)
    }
}

impl RoutedPromiseListener<DomTypeHolder, Option<LoginFormSubmission>> for CredentialsContainer {
    fn handle_response(
        &self,
        cx: &mut JSContext,
        response: Option<LoginFormSubmission>,
        promise: &RootedPromise,
    ) {
        let credential = response.map(|submission| {
            PasswordCredential::new(
                cx,
                &self.global(),
                USVString(submission.username),
                USVString(submission.origin),
                USVString(submission.password),
            )
        });
        promise.resolve_native(cx, &credential);
    }
}

impl CredentialsContainerMethods<DomTypeHolder> for CredentialsContainer {
    /// <https://www.w3.org/TR/credential-management-1/#dom-credentialscontainer-get>
    fn Get(
        &self,
        cx: &mut CurrentRealm,
        options: &CredentialRequestOptions<DomTypeHolder>,
    ) -> Fallible<RootedPromise> {
        self.request_credential(cx, options)
    }

    /// <https://www.w3.org/TR/credential-management-1/#dom-credentialscontainer-store>
    fn Store(&self, cx: &mut CurrentRealm, credential: &Credential) -> Fallible<RootedPromise> {
        self.store_credential(cx, credential)
    }

    /// <https://www.w3.org/TR/credential-management-1/#dom-credentialscontainer-create>
    fn Create(
        &self,
        cx: &mut CurrentRealm,
        options: &CredentialCreationOptions<DomTypeHolder>,
    ) -> Fallible<RootedPromise> {
        self.create_credential(cx, options)
    }

    /// <https://www.w3.org/TR/credential-management-1/#dom-credentialscontainer-preventsilentaccess>
    fn PreventSilentAccess(&self, cx: &mut CurrentRealm) -> Fallible<RootedPromise> {
        let promise = Promise::new_in_realm(cx);
        let global = GlobalScope::from_current_realm(cx);
        let document = global.as_window().Document();
        if !document.is_fully_active() {
            promise.reject_error(cx, Error::InvalidState(None));
            return Ok(promise);
        }
        let origin = document.url().origin().ascii_serialization().into_owned();
        document.send_to_embedder(EmbedderMsg::PreventSilentCredentialAccess(
            document.webview_id(),
            origin,
        ));
        promise.resolve_native(cx, &());
        Ok(promise)
    }
}
