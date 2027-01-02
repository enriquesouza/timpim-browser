/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use base64::Engine;
use content_security_policy::sandboxing_directive::SandboxingFlagSet;
use embedder_traits::{DownloadRequest, EmbedderMsg};
use html5ever::{local_name, ns};
use js::context::{JSContext, NoGC};
use net_traits::blob_url_store::{UrlWithBlobClaim, parse_blob_url};
use net_traits::filemanager_thread::{FileManagerThreadMsg, ReadFileProgress};
use net_traits::request::Referrer;
use net_traits::{CoreResourceMsg, ReferrerPolicy};
use num_traits::ToPrimitive;
use profile_traits::generic_callback as profile_generic_callback;
use script_bindings::cell::DomRefCell;
use servo_base::generic_channel::GenericSend;
use servo_url::ServoUrl;

use crate::dom::activation::Activatable;
use crate::dom::bindings::codegen::Bindings::EventBinding::EventMethods;
use crate::dom::bindings::codegen::Bindings::MouseEventBinding::MouseEventMethods;
use crate::dom::bindings::conversions::DerivedFrom;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::str::{DOMString, USVString};
use crate::dom::element::attributes::storage::AttrRef;
use crate::dom::element::{AttributeMutation, Element};
use crate::dom::event::Event;
use crate::dom::eventtarget::EventTarget;
use crate::dom::html::htmlimageelement::HTMLImageElement;
use crate::dom::html::links::relations::{follow_hyperlink, hyperlink_referrer_policy};
use crate::dom::html::textual::htmlanchorelement::HTMLAnchorElement;
use crate::dom::links::relations::LinkRelations;
use crate::dom::mouseevent::MouseEvent;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::svg::svgaelement::SVGAElement;
use crate::dom::urlhelper::UrlHelper;
use crate::url::ensure_blob_referenced_by_url_is_kept_alive;

pub(crate) trait HyperlinkElement {
    fn get_url(&self) -> &DomRefCell<Option<UrlWithBlobClaim>>;
    fn relations(&self) -> LinkRelations;
    fn full_href_url_for_user_interface(&self) -> Option<ServoUrl>;
}

/// <https://html.spec.whatwg.org/multipage/#htmlhyperlinkelementutils>
pub(crate) trait HyperlinkElementTraits {
    fn get_hash(&self, no_gc: &NoGC) -> USVString;
    fn set_hash(&self, cx: &mut JSContext, value: USVString);
    fn get_host(&self, no_gc: &NoGC) -> USVString;
    fn set_host(&self, cx: &mut JSContext, value: USVString);
    fn get_hostname(&self, no_gc: &NoGC) -> USVString;
    fn set_hostname(&self, cx: &mut JSContext, value: USVString);
    fn get_href(&self, no_gc: &NoGC) -> USVString;
    fn get_origin(&self, no_gc: &NoGC) -> USVString;
    fn get_password(&self, no_gc: &NoGC) -> USVString;
    fn set_password(&self, cx: &mut JSContext, value: USVString);
    fn get_pathname(&self, no_gc: &NoGC) -> USVString;
    fn set_pathname(&self, cx: &mut JSContext, value: USVString);
    fn get_port(&self, no_gc: &NoGC) -> USVString;
    fn set_port(&self, cx: &mut JSContext, value: USVString);
    fn get_protocol(&self, no_gc: &NoGC) -> USVString;
    fn set_protocol(&self, cx: &mut JSContext, value: USVString);
    fn get_search(&self, no_gc: &NoGC) -> USVString;
    fn set_search(&self, cx: &mut JSContext, value: USVString);
    fn get_username(&self, no_gc: &NoGC) -> USVString;
    fn set_url(&self, no_gc: &NoGC);
    fn set_username(&self, cx: &mut JSContext, value: USVString);
    fn update_href(&self, cx: &mut JSContext, url: String);
    fn reinitialize_url(&self, no_gc: &NoGC);
    fn attribute_mutated_for_hyperlinks(
        &self,
        no_gc: &NoGC,
        attr: AttrRef<'_>,
        mutation: AttributeMutation,
    );
}

impl<T: HyperlinkElement + DerivedFrom<Element> + Castable + NodeTraits> HyperlinkElementTraits
    for T
{
    /// <https://html.spec.whatwg.org/multipage/#dom-hyperlink-hash>
    fn get_hash(&self, no_gc: &NoGC) -> USVString {
        // Step 1. Reinitialize url.
        self.reinitialize_url(no_gc);

        // Step 2. Let url be this's url.
        match *self.get_url().borrow() {
            // Step 3. If url is null, or url's fragment is either null or the empty string, return
            // the empty string.
            None => USVString(String::new()),
            Some(ref url) if url.fragment().is_none() || url.fragment() == Some("") => {
                USVString(String::new())
            },
            Some(ref url) => {
                // Step 4. Return "#", followed by url's fragment.
                UrlHelper::Hash(url)
            },
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-hyperlink-hash>
    fn set_hash(&self, cx: &mut JSContext, value: USVString) {
        // Step 1. Reinitialize url.
        self.reinitialize_url(cx.no_gc());

        // Step 2. Let url be this's url.
        // Step 3. If url is null, then return.
        let url = {
            let mut url = self.get_url().safe_borrow_mut(cx.no_gc());
            let Some(url) = url.as_mut() else {
                return;
            };

            // Step 4. If the given value is the empty string, set url's fragment to null.
            // Note this step is taken care of by UrlHelper::SetHash when the value is Some
            // Steps 5. Otherwise:
            // Step 5.1. Let input be the given value with a single leading "#" removed, if any.
            // Step 5.2. Set url's fragment to the empty string.
            // Note these steps are taken care of by UrlHelper::SetHash
            // Step 5.4.  Basic URL parse input, with url as url and fragment state as state
            // override.
            UrlHelper::SetHash(url, value);
            url.as_str().to_owned()
        };

        // Step 6. Update href.
        self.update_href(cx, url);
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-hyperlink-host>
    fn get_host(&self, no_gc: &NoGC) -> USVString {
        // Step 1. Reinitialize url.
        self.reinitialize_url(no_gc);

        // Step 2. Let url be this's url.
        match *self.get_url().borrow() {
            // Step 3. If url or url's host is null, return the empty string.
            None => USVString(String::new()),
            Some(ref url) => {
                if url.host().is_none() {
                    USVString(String::new())
                } else {
                    // Step 4. If url's port is null, return url's host, serialized.
                    // Step 5. Return url's host, serialized, followed by ":" and url's port,
                    // serialized.
                    UrlHelper::Host(url)
                }
            },
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-hyperlink-host>
    fn set_host(&self, cx: &mut JSContext, value: USVString) {
        // Step 1. Reinitialize url.
        self.reinitialize_url(cx.no_gc());

        // Step 2. Let url be this's url.
        let url = {
            let mut url = self.get_url().safe_borrow_mut(cx.no_gc());
            let url = match url.as_mut() {
                // Step 3. If url or url's host is null, return the empty string.
                Some(ref url) if url.cannot_be_a_base() => return,
                None => return,
                Some(url) => url,
            };

            // Step 4. Basic URL parse the given value, with url as url and host state as state
            // override.
            UrlHelper::SetHost(url, value);
            url.as_str().to_owned()
        };

        // Step 5. Update href.
        self.update_href(cx, url);
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-hyperlink-hostname>
    fn get_hostname(&self, no_gc: &NoGC) -> USVString {
        // Step 1. Reinitialize url.
        self.reinitialize_url(no_gc);

        // Step 2. Let url be this's url.
        match *self.get_url().borrow() {
            // Step 3. If url or url's host is null, return the empty string.
            None => USVString(String::new()),
            Some(ref url) => {
                // Step 4. Return url's host, serialized.
                UrlHelper::Hostname(url)
            },
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-hyperlink-hostname>
    fn set_hostname(&self, cx: &mut JSContext, value: USVString) {
        // Step 1. Reinitialize url.
        self.reinitialize_url(cx.no_gc());

        // Step 2. Let url be this's url.
        let url = {
            let mut url = self.get_url().safe_borrow_mut(cx.no_gc());
            let url = match url.as_mut() {
                // Step 3. If url is null or url has an opaque path, then return.
                None => return,
                Some(ref url) if url.cannot_be_a_base() => return,
                Some(url) => url,
            };

            // Step 4. Basic URL parse the given value, with url as url and hostname state as state
            // override.
            UrlHelper::SetHostname(url, value);
            url.as_str().to_owned()
        };

        // Step 5. Update href.
        self.update_href(cx, url);
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-hyperlink-href>
    fn get_href(&self, no_gc: &NoGC) -> USVString {
        // Step 1. Reinitialize url.
        self.reinitialize_url(no_gc);

        // Step 2. Let url be this's url.
        USVString(match *self.get_url().borrow() {
            None => {
                // Step 3. If url is null and this has no href content attribute, return the
                // empty string.
                // Step 4. Otherwise, if url is null, return this's href content attribute's value.
                self.upcast::<Element>()
                    .get_attribute_string_value(&local_name!("href"))
                    .unwrap_or_default()
            },
            // Step 5. Return url, serialized.
            Some(ref url) => url.as_str().to_owned(),
        })
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-hyperlink-origin>
    fn get_origin(&self, no_gc: &NoGC) -> USVString {
        // Step 1. Reinitialize url.
        self.reinitialize_url(no_gc);

        USVString(match *self.get_url().borrow() {
            // Step 2. If this's url is null, return the empty string.
            None => String::new(),
            // Step 3. Return the serialization of this's url's origin.
            Some(ref url) => url.origin().ascii_serialization().into_owned(),
        })
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-hyperlink-password>
    fn get_password(&self, no_gc: &NoGC) -> USVString {
        // Step 1. Reinitialize url.
        self.reinitialize_url(no_gc);

        // Step 2. Let url be this's url.
        match *self.get_url().borrow() {
            // Step 3. If url is null, then return the empty string.
            None => USVString(String::new()),
            // Steps 4. Return url's password.
            Some(ref url) => UrlHelper::Password(url),
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-hyperlink-password>
    fn set_password(&self, cx: &mut JSContext, value: USVString) {
        // Step 1. Reinitialize url.
        self.reinitialize_url(cx.no_gc());

        let url = {
            // Step 2. Let url be this's url.
            let mut url = self.get_url().safe_borrow_mut(cx.no_gc());
            let url = match url.as_mut() {
                // Step 3. If url is null or url cannot have a username/password/port, then return.
                None => return,
                Some(ref url) if url.host().is_none() || url.cannot_be_a_base() => return,
                Some(url) => url,
            };

            // Step 4. Set the password, given url and the given value.
            UrlHelper::SetPassword(url, value);
            url.as_str().to_owned()
        };

        // Step 5. Update href.
        self.update_href(cx, url);
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-hyperlink-pathname>
    fn get_pathname(&self, no_gc: &NoGC) -> USVString {
        // Step 1. Reinitialize url.
        self.reinitialize_url(no_gc);

        // Step 2. Let url be this's url.
        match *self.get_url().borrow() {
            // Step 3. If url is null, then return the empty string.
            None => USVString(String::new()),
            // Steps 4. Return the result of URL path serializing url.
            Some(ref url) => UrlHelper::Pathname(url),
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-hyperlink-pathname>
    fn set_pathname(&self, cx: &mut JSContext, value: USVString) {
        // Step 1. Reinitialize url.
        self.reinitialize_url(cx.no_gc());

        // Step 2. Let url be this's url.
        let url = {
            let mut url = self.get_url().safe_borrow_mut(cx.no_gc());
            let url = match url.as_mut() {
                // Step 3. If url is null or url has an opaque path, then return.
                None => return,
                Some(ref url) if url.cannot_be_a_base() => return,
                Some(url) => url,
            };

            // Step 4. Set url's path to the empty list.
            // Step 5. Basic URL parse the given value, with url as url and path start state as state override.
            UrlHelper::SetPathname(url, value);
            url.as_str().to_owned()
        };

        // Step 6. Update href.
        self.update_href(cx, url);
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-hyperlink-port>
    fn get_port(&self, no_gc: &NoGC) -> USVString {
        // Step 1. Reinitialize url.
        self.reinitialize_url(no_gc);

        // Step 2. Let url be this's url.
        match *self.get_url().borrow() {
            // Step 3. If url or url's port is null, return the empty string.
            None => USVString(String::new()),
            // Step 4. Return url's port, serialized.
            Some(ref url) => UrlHelper::Port(url),
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-hyperlink-port>
    fn set_port(&self, cx: &mut JSContext, value: USVString) {
        // Step 1. Reinitialize url.
        self.reinitialize_url(cx.no_gc());

        // Step 2. Let url be this's url.
        let url = {
            let mut url = self.get_url().safe_borrow_mut(cx.no_gc());
            let url = match url.as_mut() {
                // Step 3. If url is null or url cannot have a username/password/port, then return.
                // https://url.spec.whatwg.org/#cannot-have-a-username-password-port
                // > A URL cannot have a username/password/port if its host is
                // > null or the empty string, or its scheme is "file".
                None => return,
                Some(ref url)
                    if url.host().is_none() || url.cannot_be_a_base() || url.scheme() == "file" =>
                {
                    return;
                },
                Some(url) => url,
            };

            // Step 4. If the given value is the empty string, then set url's port to null.
            // Step 5. Otherwise, basic URL parse the given value, with url as url and port state as
            // state override.
            UrlHelper::SetPort(url, value);
            url.as_str().to_owned()
        };

        // Step 6. Update href.
        self.update_href(cx, url);
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-hyperlink-protocol>
    fn get_protocol(&self, no_gc: &NoGC) -> USVString {
        // Step 1. Reinitialize url.
        self.reinitialize_url(no_gc);

        match *self.get_url().borrow() {
            // Step 2. If this's url is null, return ":".
            None => USVString(":".to_owned()),
            // Step 3. Return this's url's scheme, followed by ":".
            Some(ref url) => UrlHelper::Protocol(url),
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-hyperlink-protocol>
    fn set_protocol(&self, cx: &mut JSContext, value: USVString) {
        // Step 1. Reinitialize url.
        self.reinitialize_url(cx.no_gc());

        let url = {
            let mut url = self.get_url().safe_borrow_mut(cx.no_gc());
            let url = match url.as_mut() {
                // Step 2. If this's url is null, then return.
                None => return,
                Some(url) => url,
            };

            // Step 3. Basic URL parse the given value, followed by ":", with this's url as url and
            // scheme start state as state override.
            UrlHelper::SetProtocol(url, value);
            url.as_str().to_owned()
        };

        // Step 4. Update href.
        self.update_href(cx, url);
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-hyperlink-search>
    fn get_search(&self, no_gc: &NoGC) -> USVString {
        // Step 1. Reinitialize url.
        self.reinitialize_url(no_gc);

        // Step 2. Let url be this's url.
        match *self.get_url().borrow() {
            // Step 3. If url is null, or url's query is either null or the empty string, return the
            // empty string.
            // Step 4. Return "?", followed by url's query.
            // Note: This is handled in UrlHelper::Search
            None => USVString(String::new()),
            Some(ref url) => UrlHelper::Search(url),
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-hyperlink-search>
    fn set_search(&self, cx: &mut JSContext, value: USVString) {
        // Step 1. Reinitialize url.
        self.reinitialize_url(cx.no_gc());

        // Step 2. Let url be this's url.
        let url = {
            let mut url = self.get_url().safe_borrow_mut(cx.no_gc());
            let url = match url.as_mut() {
                // Step 3. If url is null, terminate these steps.
                None => return,
                Some(url) => url,
            };

            // Step 4. If the given value is the empty string, set url's query to null.
            // Step 5. Otherwise:
            // Note: Inner steps are handled by UrlHelper::SetSearch
            UrlHelper::SetSearch(url, value);
            url.as_str().to_owned()
        };

        // Step 6. Update href.
        self.update_href(cx, url);
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-hyperlink-username>
    fn get_username(&self, no_gc: &NoGC) -> USVString {
        // Step 1. Reinitialize url.
        self.reinitialize_url(no_gc);

        match *self.get_url().borrow() {
            // Step 2. If this's url is null, return the empty string.
            None => USVString(String::new()),
            // Step 3. Return this's url's username.
            Some(ref url) => UrlHelper::Username(url),
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#concept-hyperlink-url-set>
    fn set_url(&self, no_gc: &NoGC) {
        // Step 1. Set this element's url to null.
        *self.get_url().safe_borrow_mut(no_gc) = None;

        let attribute = self
            .upcast::<Element>()
            .get_attribute_string_ref(&local_name!("href"));

        // Step 2. If this element's href content attribute is absent, then return.
        let Some(attribute) = attribute else {
            return;
        };
        let attribute = attribute.as_attr_ref();

        let document = self.owner_document();
        let global = self.owner_global();

        // Step 3. Let url be the result of encoding-parsing a URL given this element's href content
        // attribute's value, relative to this element's node document.
        let url = document.encoding_parse_a_url(&attribute.value());

        // Step 4. If url is not failure, then set this element's url to url.
        if let Ok(url) = url {
            *self.get_url().safe_borrow_mut(no_gc) =
                Some(ensure_blob_referenced_by_url_is_kept_alive(&global, url));
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-hyperlink-username>
    fn set_username(&self, cx: &mut JSContext, value: USVString) {
        // Step 1. Reinitialize url.
        self.reinitialize_url(cx.no_gc());

        // Step 2. Let url be this's url.
        let url = {
            let mut url = self.get_url().safe_borrow_mut(cx.no_gc());
            let url = match url.as_mut() {
                // Step 3. If url is null or url cannot have a username/password/port, then return.
                None => return,
                Some(ref url) if url.host().is_none() || url.cannot_be_a_base() => return,
                Some(url) => url,
            };

            // Step 4. Set the username, given url and the given value.
            UrlHelper::SetUsername(url, value);
            url.as_str().to_owned()
        };

        // Step 5. Update href.
        self.update_href(cx, url);
    }

    /// <https://html.spec.whatwg.org/multipage/#api-for-a-and-area-elements:update-href>
    fn update_href(&self, cx: &mut JSContext, url: String) {
        // > To update href for an HTMLAnchorElement or HTMLAreaElement element,
        // > set the element's href content attribute's value to the element's url, serialized.
        self.upcast::<Element>().set_string_attribute(
            cx,
            &local_name!("href"),
            DOMString::from(url),
        );
    }

    /// <https://html.spec.whatwg.org/multipage/#reinitialise-url>
    fn reinitialize_url(&self, no_gc: &NoGC) {
        // Step 1. If the element's url is non-null, its scheme is "blob", and it has an opaque
        // path, then terminate these steps.
        match *self.get_url().borrow() {
            Some(ref url) if url.scheme() == "blob" && url.cannot_be_a_base() => return,
            _ => (),
        }

        // Step 2. Set the url.
        self.set_url(no_gc);
    }

    /// <https://html.spec.whatwg.org/multipage/#api-for-a-and-area-elements:concept-element-attributes-change-ext>
    fn attribute_mutated_for_hyperlinks(
        &self,
        no_gc: &NoGC,
        attr: AttrRef<'_>,
        mutation: AttributeMutation,
    ) {
        // Step 1. If namespace is not null, then return.
        if attr.namespace() != &ns!() {
            return;
        }
        // Step 2. If oldValue equals value, then return.
        if mutation.old_value(attr) == mutation.new_value(attr).map(|value| value.to_string()) {
            return;
        }
        // Step 3. If localName is href, then set the url given element.
        if attr.local_name() == &local_name!("href") {
            self.set_url(no_gc);
        }
        // Step 4. If localName is href, referrerpolicy, or rel,
        // then consider speculative loads given element's node document.
        // TODO
    }
}

impl<T: HyperlinkElement + DerivedFrom<Element> + Castable> Activatable for T {
    fn as_element(&self) -> &Element {
        self.upcast::<Element>()
    }

    /// <https://html.spec.whatwg.org/multipage/#links-created-by-a-and-area-elements%3Aactivation-behaviour>
    fn is_instance_activatable(&self) -> bool {
        // Step 1. If element has no href attribute, then return.
        self.as_element().has_attribute(&local_name!("href"))
            // This is not specified, but is what browsers do. They disable any anchor
            // interaction if it is marked as contenteditable
            && !self.as_element().has_attribute(&local_name!("contenteditable"))
    }

    /// <https://html.spec.whatwg.org/multipage/#links-created-by-a-and-area-elements:activation-behaviour>
    fn activation_behavior(
        &self,
        cx: &mut js::context::JSContext,
        event: &Event,
        target: &EventTarget,
    ) {
        let element = self.as_element();

        // Step 3. If element is an a element, and event's target is an img
        // with an ismap attribute specified:
        let hyperlink_suffix = if (element.is::<HTMLAnchorElement>() || element.is::<SVGAElement>()) &&
            let Some(target_element) = target.downcast::<Element>() &&
            target.is::<HTMLImageElement>() &&
            target_element.has_attribute(&local_name!("ismap"))
        {
            // Step 3.2. If event's isTrusted attribute is initialized to true,
            // then set x to the distance in CSS pixels from the left edge of the image
            // to the location of the click, and set y to the distance in CSS pixels
            // from the top edge of the image to the location of the click.
            let (x, y) = if event.IsTrusted() {
                let target_node = target_element.upcast::<Node>();
                let rect = target_node.border_box(cx).unwrap_or_default();
                let mouse_event = event.downcast::<MouseEvent>().unwrap();

                (
                    // Step 3.3. If x is negative, set x to 0.
                    (mouse_event.ClientX().to_f32().unwrap() - rect.origin.x.to_f32_px()).max(0.0),
                    // Step 3.4. If y is negative, set y to 0.
                    (mouse_event.ClientY().to_f32().unwrap() - rect.origin.y.to_f32_px()).max(0.0),
                )
            } else {
                // Step 3.1. Let x and y be 0.
                Default::default()
            };

            // Step 3.5. Set hyperlinkSuffix to the concatenation of U+003F (?),
            // the value of x expressed as a base-ten integer using ASCII digits, U+002C (,),
            // and the value of y expressed as a base-ten integer using ASCII digits.
            Some(format!("?{},{}", x, y))
        } else {
            // Step 2. Let hyperlinkSuffix be null.
            None
        };

        // Step 4. Let userInvolvement be event's user navigation involvement.
        // TODO

        // Step 5. If the user has expressed a preference to download the hyperlink,
        // then set userInvolvement to "browser UI".
        // TODO

        // Step 6. If element has a download attribute,
        // or if the user has expressed a preference to download the hyperlink,
        // then download the hyperlink created by element with hyperlinkSuffix set
        // to hyperlinkSuffix and userInvolvement set to userInvolvement.
        if element.has_attribute(&local_name!("download")) {
            let document = element.owner_document();
            if document.has_active_sandboxing_flag(
                SandboxingFlagSet::SANDBOXED_DOWNLOADS_BROWSING_CONTEXT_FLAG,
            ) {
                return;
            }
            if element.cannot_navigate() {
                return;
            }
            let Some(mut href) = element.get_attribute_string_value(&local_name!("href")) else {
                return;
            };
            if let Some(suffix) = hyperlink_suffix {
                href.push_str(&suffix);
            }
            let Ok(url) = document.encoding_parse_a_url(&href) else {
                return;
            };
            if url.scheme() == "javascript" {
                return;
            }
            // Per HTML "download the hyperlink": only honor `<a download="name">` when
            // the target URL is same-origin with the document or an inline `blob:`/`data:` URL.
            let allow_suggested_filename = matches!(url.scheme(), "blob" | "data")
                || &url.origin() == document.origin().immutable();
            let suggested_filename = if allow_suggested_filename {
                element
                    .get_attribute_string_value(&local_name!("download"))
                    .filter(|name| !name.is_empty())
            } else {
                None
            };
            let referrer_policy = hyperlink_referrer_policy(element, self.relations());
            let window = document.window();
            let global = window.as_global_scope();
            let referrer = if referrer_policy == ReferrerPolicy::NoReferrer {
                None
            } else {
                match global.get_referrer() {
                    Referrer::Client(url) | Referrer::ReferrerUrl(url) => Some(url.into_url()),
                    Referrer::NoReferrer => None,
                }
            };
            if url.scheme() == "blob" {
                let claimed = ensure_blob_referenced_by_url_is_kept_alive(global, url);
                let Ok(blob_id) = parse_blob_url(&claimed) else {
                    return;
                };
                let origin = global.origin().immutable().clone();
                let embedder_chan = global.script_to_embedder_chan().clone();
                let webview_id = document.webview_id();
                let mut content_type: Option<String> = None;
                let mut blob_filename: Option<String> = None;
                let mut bytes: Vec<u8> = Vec::new();
                let mut failed = false;
                let mut blob_claim = Some(claimed);
                const MAX_BLOB_DOWNLOAD_BYTES: usize = 64 * 1024 * 1024;

                let Ok(chan) = profile_generic_callback::GenericCallback::new(move |msg| {
                    if failed {
                        return;
                    }
                    match msg {
                        Ok(Ok(ReadFileProgress::Meta(blob_buf))) => {
                            if !blob_buf.type_string.is_empty() {
                                content_type = Some(blob_buf.type_string);
                            }
                            if blob_filename.is_none() {
                                blob_filename = blob_buf.filename;
                            }
                            if blob_buf.bytes.len() > MAX_BLOB_DOWNLOAD_BYTES {
                                failed = true;
                                bytes.clear();
                                let _ = blob_claim.take();
                                return;
                            }
                            bytes.extend_from_slice(&blob_buf.bytes);
                        },
                        Ok(Ok(ReadFileProgress::Partial(chunk))) => {
                            if bytes.len().saturating_add(chunk.len()) > MAX_BLOB_DOWNLOAD_BYTES {
                                failed = true;
                                bytes.clear();
                                let _ = blob_claim.take();
                                return;
                            }
                            bytes.extend_from_slice(&chunk);
                        },
                        Ok(Ok(ReadFileProgress::EOF)) => {
                            let _ = blob_claim.take();
                            let mime = content_type
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| {
                                    !s.is_empty()
                                        && !s.contains(',')
                                        && !s.bytes().any(|b| b.is_ascii_control())
                                })
                                .unwrap_or("application/octet-stream");
                            let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
                            let data_url = url::Url::parse(&format!(
                                "data:{mime};base64,{encoded}"
                            ))
                            .or_else(|_| {
                                url::Url::parse(&format!(
                                    "data:application/octet-stream;base64,{encoded}"
                                ))
                            });
                            let Ok(data_url) = data_url else {
                                return;
                            };
                            let final_suggested =
                                suggested_filename.clone().or_else(|| blob_filename.clone());
                            let _ = embedder_chan.send(EmbedderMsg::RequestDownload(
                                webview_id,
                                DownloadRequest {
                                    url: data_url,
                                    suggested_filename: final_suggested,
                                    content_type: Some(mime.to_owned()),
                                    content_length: Some(bytes.len() as u64),
                                    referrer: referrer.clone(),
                                },
                            ));
                        },
                        Ok(Err(_)) | Err(_) => {
                            failed = true;
                            bytes.clear();
                            let _ = blob_claim.take();
                        },
                    }
                }) else {
                    return;
                };
                let resource_threads = global.resource_threads();
                let _ = resource_threads.send(CoreResourceMsg::ToFileManager(
                    FileManagerThreadMsg::ReadFile(chan, blob_id, origin),
                ));
                return;
            }
            document.send_to_embedder(EmbedderMsg::RequestDownload(
                document.webview_id(),
                DownloadRequest {
                    url: url.into_url(),
                    suggested_filename,
                    content_type: None,
                    content_length: None,
                    referrer,
                },
            ));
            return;
        }

        // Step 7. Otherwise, follow the hyperlink created by element with hyperlinkSuffix
        // set to hyperlinkSuffix and userInvolvement set to userInvolvement.
        follow_hyperlink(cx, element, self.relations(), hyperlink_suffix);
    }
}
