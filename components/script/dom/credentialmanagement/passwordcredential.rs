/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use html5ever::local_name;
use js::context::JSContext;
use js::gc::HandleObject;
use script_bindings::codegen::GenericBindings::PasswordCredentialBinding::PasswordCredentialData;
use script_bindings::codegen::GenericBindings::WindowBinding::WindowMethods;
use script_bindings::error::{Error, Fallible};
use script_bindings::reflector::reflect_dom_object_with_proto;
use script_bindings::str::{DOMString, USVString};
use servo_url::ServoUrl;

use crate::dom::bindings::codegen::Bindings::HTMLFormControlsCollectionBinding::HTMLFormControlsCollectionMethods;
use crate::dom::bindings::codegen::Bindings::HTMLFormElementBinding::HTMLFormElementMethods;
use crate::dom::bindings::codegen::Bindings::HTMLInputElementBinding::HTMLInputElementMethods;
use crate::dom::bindings::codegen::Bindings::PasswordCredentialBinding::PasswordCredentialMethods;
use crate::dom::bindings::codegen::DomTypeHolder::DomTypeHolder;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::DomRoot;
use crate::dom::credentialmanagement::credential::Credential;
use crate::dom::element::Element;
use crate::dom::globalscope::GlobalScope;
use crate::dom::html::form_controls::htmlinputelement::HTMLInputElement;
use crate::dom::html::form_controls::input_type::InputType;
use crate::dom::htmlformelement::HTMLFormElement;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct PasswordCredential {
    credential: Credential,
    name: USVString,
    icon_url: USVString,
    origin: USVString,
    password: USVString,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AutocompleteField {
    Username,
    CurrentPassword,
    NewPassword,
    Name,
    Photo,
}

/// Extract the credential-relevant autofill field token from an HTML
/// `autocomplete` attribute value (e.g. `"section-login username webauthn"`).
fn parse_autocomplete_field(attr: &str) -> Option<AutocompleteField> {
    let mut tokens = attr.split_ascii_whitespace().rev().peekable();
    // Ignore optional trailing `webauthn` modifier token per HTML/WebAuthn.
    if tokens
        .peek()
        .is_some_and(|token| token.eq_ignore_ascii_case("webauthn"))
    {
        tokens.next();
    }
    let field = tokens.next()?;
    if field.eq_ignore_ascii_case("username") {
        Some(AutocompleteField::Username)
    } else if field.eq_ignore_ascii_case("current-password") {
        Some(AutocompleteField::CurrentPassword)
    } else if field.eq_ignore_ascii_case("new-password") {
        Some(AutocompleteField::NewPassword)
    } else if field.eq_ignore_ascii_case("name") {
        Some(AutocompleteField::Name)
    } else if field.eq_ignore_ascii_case("photo") {
        Some(AutocompleteField::Photo)
    } else {
        None
    }
}

/// Validate and resolve an optional `iconURL` against the document's base URL.
fn resolve_icon_url(base_url: &ServoUrl, raw: Option<&str>) -> Fallible<USVString> {
    let Some(raw) = raw else {
        return Ok(USVString::default());
    };
    if raw.is_empty() {
        return Ok(USVString::default());
    }
    let parsed = ServoUrl::parse_with_base(Some(base_url), raw)
        .map_err(|_| Error::Syntax(Some("Invalid iconURL".to_owned())))?;
    Ok(USVString(parsed.into_string()))
}

impl PasswordCredential {
    /// The origin this credential was created for, as supplied by page script
    /// or inherited from the constructing document.
    pub(crate) fn origin(&self) -> &str {
        &self.origin.0
    }

    /// The password this credential carries. Treat as a secret: never log it.
    pub(crate) fn password(&self) -> &str {
        &self.password.0
    }

    /// Create a credential object to hand back to page script, e.g. from
    /// `navigator.credentials.get()`.
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        id: USVString,
        origin: USVString,
        password: USVString,
    ) -> DomRoot<PasswordCredential> {
        Self::new_with_proto(
            cx,
            global,
            None,
            id,
            USVString::default(),
            USVString::default(),
            origin,
            password,
        )
    }

    /// Build a `PasswordCredential` from a `PasswordCredentialData` dictionary.
    /// <https://www.w3.org/TR/credential-management-1/#dom-passwordcredential-passwordcredential-data>
    pub(crate) fn from_data(
        cx: &mut JSContext,
        global: &Window,
        proto: Option<HandleObject>,
        data: &PasswordCredentialData,
    ) -> Fallible<DomRoot<PasswordCredential>> {
        if data.parent.id.0.is_empty() {
            return Err(Error::Type(
                c"PasswordCredential id must not be empty".to_owned(),
            ));
        }
        if data.password.0.is_empty() {
            return Err(Error::Type(
                c"PasswordCredential password must not be empty".to_owned(),
            ));
        }
        let document = global.Document();
        let origin = data.origin.clone().unwrap_or_else(|| {
            USVString(document.url().origin().ascii_serialization().into_owned())
        });
        let name = data.name.clone().unwrap_or_default();
        let icon_url = resolve_icon_url(
            &document.base_url(),
            data.iconURL.as_ref().map(|url| url.0.as_str()),
        )?;
        Ok(Self::new_with_proto(
            cx,
            global.as_global_scope(),
            proto,
            data.parent.id.clone(),
            name,
            icon_url,
            origin,
            data.password.clone(),
        ))
    }

    /// Build a `PasswordCredential` by extracting credential fields from an
    /// `HTMLFormElement` per Credential Management Level 1.
    /// <https://www.w3.org/TR/credential-management-1/#dom-passwordcredential-passwordcredential>
    pub(crate) fn from_form(
        cx: &mut JSContext,
        global: &Window,
        proto: Option<HandleObject>,
        form: &HTMLFormElement,
    ) -> Fallible<DomRoot<PasswordCredential>> {
        let elements = form.Elements(cx);
        let len = elements.Length(cx);

        let mut explicit_username: Option<String> = None;
        let mut fallback_username_before_pw: Option<String> = None;
        let mut fallback_username_any: Option<String> = None;
        let mut explicit_new_password: Option<String> = None;
        let mut explicit_current_password: Option<String> = None;
        let mut fallback_password: Option<String> = None;
        let mut name: Option<String> = None;
        let mut icon_url_raw: Option<String> = None;

        for idx in 0..len {
            let Some(element) = elements.IndexedGetter(cx, idx) else {
                continue;
            };
            let Some(input) = element.downcast::<HTMLInputElement>() else {
                continue;
            };
            if input.is_form_element_disabled() {
                continue;
            }
            let value = String::from(input.Value());
            if value.is_empty() {
                continue;
            }

            let autocomplete = input
                .upcast::<Element>()
                .get_attribute_string_value(&local_name!("autocomplete"))
                .and_then(|attr| parse_autocomplete_field(&attr));

            match autocomplete {
                Some(AutocompleteField::Username) => {
                    explicit_username = Some(value);
                },
                Some(AutocompleteField::NewPassword) => {
                    explicit_new_password = Some(value);
                },
                Some(AutocompleteField::CurrentPassword) => {
                    explicit_current_password = Some(value);
                },
                Some(AutocompleteField::Name) => {
                    name = Some(value);
                },
                Some(AutocompleteField::Photo) => {
                    icon_url_raw = Some(value);
                },
                None => match *input.input_type() {
                    InputType::Password(_) => {
                        if fallback_password.is_none() {
                            fallback_password = Some(value);
                        }
                    },
                    InputType::Email(_) | InputType::Text(_) => {
                        let seen_password = explicit_new_password.is_some()
                            || explicit_current_password.is_some()
                            || fallback_password.is_some();
                        if !seen_password {
                            fallback_username_before_pw = Some(value.clone());
                        }
                        if fallback_username_any.is_none() {
                            fallback_username_any = Some(value);
                        }
                    },
                    _ => {},
                },
            }
        }

        let id = explicit_username
            .or(fallback_username_before_pw)
            .or(fallback_username_any)
            .ok_or_else(|| {
                Error::Type(c"Form does not contain a non-empty username field".to_owned())
            })?;
        let password = explicit_new_password
            .or(explicit_current_password)
            .or(fallback_password)
            .ok_or_else(|| {
                Error::Type(c"Form does not contain a non-empty password field".to_owned())
            })?;

        let document = global.Document();
        let origin = USVString(document.url().origin().ascii_serialization().into_owned());
        let icon_url = resolve_icon_url(&document.base_url(), icon_url_raw.as_deref())?;
        Ok(Self::new_with_proto(
            cx,
            global.as_global_scope(),
            proto,
            USVString(id),
            USVString(name.unwrap_or_default()),
            icon_url,
            origin,
            USVString(password),
        ))
    }

    fn new_inherited(
        id: USVString,
        name: USVString,
        icon_url: USVString,
        origin: USVString,
        password: USVString,
    ) -> PasswordCredential {
        PasswordCredential {
            credential: Credential::new_inherited(id, DOMString::from_static("password")),
            name,
            icon_url,
            origin,
            password,
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn new_with_proto(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        id: USVString,
        name: USVString,
        icon_url: USVString,
        origin: USVString,
        password: USVString,
    ) -> DomRoot<PasswordCredential> {
        reflect_dom_object_with_proto(
            cx,
            Box::new(PasswordCredential::new_inherited(
                id, name, icon_url, origin, password,
            )),
            global,
            proto,
        )
    }
}

impl PasswordCredentialMethods<DomTypeHolder> for PasswordCredential {
    /// <https://www.w3.org/TR/credential-management-1/#dom-passwordcredential-password>
    fn Password(&self) -> USVString {
        self.password.clone()
    }

    /// <https://www.w3.org/TR/credential-management-1/#dom-credentialuserdata-name>
    fn Name(&self) -> USVString {
        self.name.clone()
    }

    /// <https://www.w3.org/TR/credential-management-1/#dom-credentialuserdata-iconurl>
    fn IconURL(&self) -> USVString {
        self.icon_url.clone()
    }

    /// <https://www.w3.org/TR/credential-management-1/#dom-passwordcredential-passwordcredential>
    fn Constructor(
        cx: &mut JSContext,
        global: &Window,
        proto: Option<HandleObject>,
        form: &HTMLFormElement,
    ) -> Fallible<DomRoot<PasswordCredential>> {
        Self::from_form(cx, global, proto, form)
    }

    /// <https://www.w3.org/TR/credential-management-1/#dom-passwordcredential-passwordcredential-data>
    fn Constructor_(
        cx: &mut JSContext,
        global: &Window,
        proto: Option<HandleObject>,
        data: &PasswordCredentialData,
    ) -> Fallible<DomRoot<PasswordCredential>> {
        Self::from_data(cx, global, proto, data)
    }
}
