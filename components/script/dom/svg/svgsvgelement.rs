/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::rc::Rc;

use atomic_refcell::AtomicRefCell;
use base64::Engine as _;
use cssparser::Parser;
use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix, local_name, ns};
use js::context::{JSContext, NoGC};
use js::rust::HandleObject;
use layout_api::SVGElementData;
use servo_url::ServoUrl;
use style::attr::{AttrValue, parse_double};
use style::parser::ParserContext;
use style::str::char_is_whitespace;
use style::stylesheets::Origin;
use style::values::specified::LengthPercentage;
use style_traits::ParsingMode;
use uuid::Uuid;
use xml5ever::serialize::TraversalScope;

use crate::dom::bindings::codegen::Bindings::CSSStylePropertiesBinding::CSSStylePropertiesMethods;
use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentMethods;
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, LayoutDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::console::Console;
use crate::dom::document::Document;
use crate::dom::element::attributes::storage::AttrRef;
use crate::dom::element::{AttributeMutation, Element};
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{
    ChildrenMutation, CloneChildrenFlag, Node, NodeDamage, NodeTraits, UnbindContext,
};
use crate::dom::svg::svggraphicselement::SVGGraphicsElement;

/// Whether a computed value is the one the image renderer starts from anyway, in which case
/// writing it would only enlarge the serialized SVG. `color` is always written: the
/// renderer's own initial color is black, whatever this document inherited from outside.
/// `display` is never copied: the layout engine reports `none` for the elements inside an
/// `<svg>`, as it draws the whole subtree as one image.
fn is_the_initial_value(name: &str, value: &str) -> bool {
    match name {
        "color" => false,
        "visibility" => value == "visible",
        _ => value == "1",
    }
}

/// Appends to `key` the computed values that [`SVGSVGElement::copy_computed_style_to_clone`]
/// bakes into the serialized image of an element: `color`, `visibility`, `opacity`, `fill`
/// and `stroke`. The same key is computed before serializing and later compared with the
/// one stored in [`SerializedSvg`] to detect a stale image (a `:hover` color inherited from
/// an ancestor, a toggled class that changes `fill`, ...). Both sides go through this
/// function so that they can never disagree on the format.
fn push_computed_style_key(
    key: &mut String,
    color: &DOMString,
    visibility: &DOMString,
    opacity: &DOMString,
    fill: &DOMString,
    stroke: &DOMString,
) {
    for value in [color, visibility, opacity, fill, stroke] {
        key.push_str(&value.str());
        key.push('|');
    }
    key.push(';');
}

/// The width/height ratio of a `viewBox` attribute value, if it is a list of four numbers
/// with a positive width and height and nothing else. See
/// <https://www.w3.org/TR/SVG11/coords.html#ViewBoxAttribute>.
fn parsed_view_box_ratio(view_box: &str) -> Option<f32> {
    let mut iter = view_box
        .split(|c| char_is_whitespace(c) || c == ',')
        .filter(|part| !part.is_empty());
    let _min_x = iter.next().and_then(|string| parse_double(string).ok())?;
    let _min_y = iter.next().and_then(|string| parse_double(string).ok())?;
    let width = iter.next().and_then(|string| parse_double(string).ok())?;
    let height = iter.next().and_then(|string| parse_double(string).ok())?;
    if width <= 0f64 || height <= 0f64 || iter.next().is_some() {
        return None;
    }
    Some((width / height) as f32)
}

/// The cached rendering of an inline `<svg>`: the subtree serialized as an XML `data:` url
/// with the document's computed styles baked in, together with the style values that were
/// baked. See [`SVGSVGElement::serialize_and_cache_subtree`].
#[derive(Clone, MallocSizeOf)]
struct SerializedSvg {
    url: ServoUrl,
    /// The value of the computed-style key when this subtree was serialized. A restyle that
    /// changes any of those styles makes the image stale; see
    /// [`SVGSVGElement::refresh_serialized_subtree_if_styles_changed`].
    style_key: String,
}

/// Whether `name` can be written verbatim as an attribute name in the XML document that
/// represents an inline `<svg>` as an image. The serializer writes attribute names as they
/// are stored, so a name that is not a valid XML `Name`, or a qualified name whose prefix
/// is not bound to any namespace in the serialized subtree, makes the XML parser used for
/// SVG images reject the whole document. HTML pages leave such names behind as framework
/// bindings (for example Alpine's `:aria-label`, `x-bind:class`, `x-on:click` or `@click`):
/// they are valid HTML attribute names, but not valid XML.
fn is_xml_attribute_name(name: &str) -> bool {
    // A colon turns the name into a qualified name with a prefix. The serializer writes
    // the local name verbatim and never declares a prefix for these HTML attributes, so
    // the XML parser sees an unbound prefix (`x-bind:class`) or an empty one (`:aria-label`,
    // which also collides with the plain `aria-label` attribute).
    if name.is_empty() || name.contains(':') {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    is_xml_name_start_char(first) && chars.all(is_xml_name_char)
}

/// <https://www.w3.org/TR/xml/#NT-NameStartChar>
fn is_xml_name_start_char(c: char) -> bool {
    matches!(c,
        'A'..='Z' |
        '_' |
        'a'..='z' |
        '\u{C0}'..='\u{D6}' |
        '\u{D8}'..='\u{F6}' |
        '\u{F8}'..='\u{2FF}' |
        '\u{370}'..='\u{37D}' |
        '\u{37F}'..='\u{1FFF}' |
        '\u{200C}'..='\u{200D}' |
        '\u{2070}'..='\u{218F}' |
        '\u{2C00}'..='\u{2FEF}' |
        '\u{3001}'..='\u{D7FF}' |
        '\u{F900}'..='\u{FDCF}' |
        '\u{FDF0}'..='\u{FFFD}' |
        '\u{10000}'..='\u{EFFFF}')
}

/// <https://www.w3.org/TR/xml/#NT-NameChar>
fn is_xml_name_char(c: char) -> bool {
    is_xml_name_start_char(c) ||
        matches!(c,
            '-' |
            '.' |
            '0'..='9' |
            '\u{B7}' |
            '\u{300}'..='\u{36F}' |
            '\u{203F}'..='\u{2040}')
}

/// Removes from the cloned `<svg>` subtree (and only from it) the attributes whose names
/// cannot be written as XML attribute names. See [`is_xml_attribute_name`]. The page's own
/// DOM keeps them; only the copy serialized into the `data:` image drops them.
///
/// `xlink:href` is special-cased: it is the common form of `<use>` (icon sprites, YouTube's
/// shadow paths) and its prefix has no `xmlns:xlink` declaration in the serialized XML, so
/// the image parser would reject it. Its value is written to SVG 2's plain `href` attribute
/// instead, which the image renderer understands and which needs no namespace declaration.
fn strip_xml_invalid_attributes(cx: &mut JSContext, root: &Node) {
    for node in root.traverse_preorder(ShadowIncluding::No) {
        let Some(element) = node.downcast::<Element>() else {
            continue;
        };
        let mut xlink_href = None;
        let invalid: Vec<_> = element
            .attrs()
            .borrow()
            .iter()
            .filter_map(|attr| {
                let local_name = attr.local_name();
                if is_xml_attribute_name(local_name) {
                    None
                } else {
                    if attr.namespace() == &ns!(xlink) && local_name == &local_name!("href") {
                        xlink_href = Some(String::from(&**attr.value()));
                    }
                    Some((attr.namespace().clone(), local_name.clone()))
                }
            })
            .collect();
        for (namespace, local_name) in invalid {
            let _ = element.remove_attribute(cx, &namespace, &local_name);
        }
        if let Some(href) = xlink_href &&
            element.get_string_attribute(&local_name!("href")).is_empty()
        {
            element.set_attribute(cx, &local_name!("href"), AttrValue::String(href));
        }
    }
}

#[dom_struct]
pub(crate) struct SVGSVGElement {
    svggraphicselement: SVGGraphicsElement,
    #[no_trace]
    uuid: Uuid,
    // The XML source of subtree rooted at this SVG element, serialized into
    // a base64 encoded `data:` url together with the computed styles that were
    // baked into it. This is cached to avoid recomputation on each layout and
    // must be invalidated when the subtree or the styles reaching it change.
    #[no_trace]
    cached_serialized_data_url: AtomicRefCell<Option<Result<SerializedSvg, ()>>>,
}

impl SVGSVGElement {
    fn new_inherited(
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGSVGElement {
        SVGSVGElement {
            svggraphicselement: SVGGraphicsElement::new_inherited(local_name, prefix, document),
            uuid: Uuid::new_v4(),
            cached_serialized_data_url: Default::default(),
        }
    }

    #[cfg_attr(crown, allow(crown::unrooted_must_root))]
    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
    ) -> DomRoot<SVGSVGElement> {
        Node::reflect_weak_referenceable_node_with_proto(
            cx,
            Rc::new(SVGSVGElement::new_inherited(local_name, prefix, document)),
            document,
            proto,
        )
    }

    pub(crate) fn serialize_and_cache_subtree(&self, cx: &mut js::context::JSContext) {
        let document_fragment = self.owner_document().CreateDocumentFragment(cx);
        let cloned_node = Node::clone(
            cx,
            self.upcast(),
            None,
            CloneChildrenFlag::CloneChildren,
            None,
        );
        if document_fragment
            .upcast::<Node>()
            .AppendChild(cx, &cloned_node)
            .is_err()
        {
            error!("Unable to clone SVG tree");
            *self.cached_serialized_data_url.borrow_mut() = Some(Err(()));
            return;
        }

        // The clone is drawn as an image, which leaves the style sheets of this document out.
        // Remember the values that were baked in so a later restyle can tell when the image
        // became stale (hover color, toggled class, ...).
        let mut style_key = String::new();
        self.copy_computed_style_to_clone(cx, self.upcast(), &cloned_node, Some(&mut style_key));

        self.process_use_elements(cx, &cloned_node);

        // The clone is serialized into an XML image below. Attributes that are valid in an
        // HTML document but not in XML (Alpine bindings such as `:aria-label` or
        // `x-bind:class`, or `@click`) would make the XML parser reject the whole image, so
        // drop them from the clone before serializing it. The live DOM is not touched.
        strip_xml_invalid_attributes(cx, &cloned_node);

        let Ok(xml_source) = cloned_node.xml_serialize(TraversalScope::IncludeNode) else {
            *self.cached_serialized_data_url.borrow_mut() = Some(Err(()));
            return;
        };

        let xml_source: String = xml_source.into();
        let base64_encoded_source = base64::engine::general_purpose::STANDARD.encode(xml_source);
        let data_url = format!("data:image/svg+xml;base64,{base64_encoded_source}");
        match ServoUrl::parse(&data_url) {
            Ok(url) => {
                *self.cached_serialized_data_url.borrow_mut() = Some(Ok(SerializedSvg {
                    url,
                    style_key,
                }));
            },
            Err(error) => {
                error!("Unable to parse serialized SVG data url: {error}");
                *self.cached_serialized_data_url.borrow_mut() = Some(Err(()));
            },
        };
    }

    /// Compare the computed styles baked into the cached serialized image with the styles
    /// computed now and serialize the subtree again when they differ, returning whether it
    /// did. Called by script after a reflow for every `<svg>` root that layout restyled: the
    /// image is an XML snapshot drawn as a replaced element, so a paint-only style change (a
    /// `:hover` color inherited from a button, a toggled class that changes `fill`, ...)
    /// never rebuilds the `<svg>` box and the cached image would keep the old style. The
    /// comparison happens here, with the same `getComputedStyle` calls the serialization
    /// uses, because layout cannot read the styles of elements under a `display: none`
    /// ancestor (the children of an `<svg>` are not styled until queried).
    pub(crate) fn refresh_serialized_subtree_if_styles_changed(
        &self,
        cx: &mut JSContext,
    ) -> bool {
        let cached_style_key = match &*self.cached_serialized_data_url.borrow() {
            Some(Ok(serialized)) => serialized.style_key.clone(),
            Some(Err(())) | None => return false,
        };
        if cached_style_key == self.computed_style_key(cx) {
            return false;
        }
        self.serialize_and_cache_subtree(cx);
        true
    }

    /// The computed styles that [`Self::copy_computed_style_to_clone`] bakes into the
    /// serialized image, for every element of this `<svg>` subtree in tree order.
    fn computed_style_key(&self, cx: &mut JSContext) -> String {
        let window = self.owner_window();
        let mut key = String::new();
        for node in self
            .upcast::<Node>()
            .traverse_preorder(ShadowIncluding::No)
        {
            let Some(element) = node.downcast::<Element>() else {
                continue;
            };
            let style = window.GetComputedStyle(cx, &element, None);
            push_computed_style_key(
                &mut key,
                &style.Color(cx),
                &style.Visibility(cx),
                &style.Opacity(cx),
                &style.Fill(cx),
                &style.Stroke(cx),
            );
        }
        key
    }

    fn process_use_elements(&self, cx: &mut JSContext, root_node: &Node) {
        for node in root_node.traverse_preorder(ShadowIncluding::No) {
            if let Some(element) = node.downcast::<Element>() &&
                element.local_name() == &local_name!("use")
            {
                self.process_single_use_element(cx, element, root_node)
            }
        }
    }

    fn process_single_use_element(
        &self,
        cx: &mut JSContext,
        use_element: &Element,
        root_node: &Node,
    ) {
        // SVG 2 puts the reference in a plain `href`; older content (icon sprites, YouTube's
        // shadow `<use>`) uses `xlink:href`. Accept both.
        let href = use_element
            .get_attribute_string_value_with_namespace(&ns!(), &local_name!("href"))
            .or_else(|| {
                use_element.get_attribute_string_value_with_namespace(
                    &ns!(xlink),
                    &local_name!("href"),
                )
            })
            .map(DOMString::from)
            .unwrap_or_default();
        let Some(id_string) = href.str().strip_prefix("#").map(DOMString::from) else {
            return;
        };

        let document = self.upcast::<Node>().owner_doc();
        let Some(referenced_element) = document.GetElementById(cx, id_string) else {
            return;
        };
        let referenced_node = referenced_element.upcast::<Node>();

        // Don't use this node if it doesn't have an `<svg>` ancestor.
        if !referenced_node
            .inclusive_ancestors_unrooted(cx.no_gc(), ShadowIncluding::No)
            .any(|ancestor| ancestor.is::<SVGSVGElement>())
        {
            return;
        };

        // Don't use this node if it already exists within the same `<svg>` element.
        if referenced_node
            .inclusive_ancestors_unrooted(cx.no_gc(), ShadowIncluding::No)
            .any(|ancestor| *ancestor == self.upcast())
        {
            return;
        };

        let cloned_node = Node::clone(
            cx,
            referenced_node,
            None,
            CloneChildrenFlag::CloneChildren,
            None,
        );
        self.copy_computed_style_to_clone(cx, referenced_node, &cloned_node, None);
        let _ = root_node.AppendChild(cx, &cloned_node);
    }

    /// Copies what the style sheets of this document say about each element of an SVG subtree
    /// to its clone, as presentation attributes. The clone is drawn as an image (see
    /// [`LayoutDom::data`]), which knows nothing of this document: neither its style sheets nor
    /// anything inherited from outside the `<svg>` reach it. `color` is written on every
    /// element, because it is what `currentColor` resolves to - icons written as
    /// `fill="currentColor"` are the commonest SVG on the web - a `fill` or `stroke` that
    /// comes from a style sheet is written where the element does not paint itself, and
    /// `visibility` and `opacity` are written only where they hide or fade the element.
    /// `style_key` receives the values that were read, for the subtree of this `<svg>`
    /// itself (not for the copies of `<use>` targets); see [`push_computed_style_key`].
    fn copy_computed_style_to_clone(
        &self,
        cx: &mut JSContext,
        original: &Node,
        clone: &Node,
        mut style_key: Option<&mut String>,
    ) {
        let window = self.owner_window();
        for (original, clone) in original
            .traverse_preorder(ShadowIncluding::No)
            .zip(clone.traverse_preorder(ShadowIncluding::No))
        {
            let (Some(original), Some(clone)) =
                (original.downcast::<Element>(), clone.downcast::<Element>())
            else {
                continue;
            };
            let style = window.GetComputedStyle(cx, &original, None);
            let color = style.Color(cx);
            let visibility = style.Visibility(cx);
            let opacity = style.Opacity(cx);
            let fill = style.Fill(cx);
            let stroke = style.Stroke(cx);
            if let Some(key) = style_key.as_mut() {
                push_computed_style_key(&mut **key, &color, &visibility, &opacity, &fill, &stroke);
            }
            for (name, value) in [
                ("color", color),
                ("visibility", visibility),
                ("opacity", opacity),
            ] {
                if value.is_empty() || is_the_initial_value(name, &value.str()) {
                    continue;
                }
                clone.set_attribute(
                    cx,
                    &LocalName::from(name),
                    AttrValue::String(value.to_string()),
                );
            }

            // A paint that comes from a style sheet of this document reaches the image only
            // if it is written out. Elements that paint themselves, through an attribute or
            // an inline style, are left alone: their paint server may be a reference that
            // would not survive the round trip through a computed value.
            if clone.get_string_attribute(&local_name!("style")).is_empty() {
                for (name, value, initial) in [
                    ("fill", fill, "rgb(0, 0, 0)"),
                    ("stroke", stroke, "none"),
                ] {
                    if value.is_empty() ||
                        value.str() == initial ||
                        !clone
                            .get_string_attribute(&LocalName::from(name))
                            .is_empty()
                    {
                        continue;
                    }
                    clone.set_attribute(
                        cx,
                        &LocalName::from(name),
                        AttrValue::String(value.to_string()),
                    );
                }
            }
        }
    }

    /// Drops the cached serialized image of this `<svg>` and makes the node dirty so it is
    /// serialized again on the next reflow. Also called by [`SVGElement`] for mutations in a
    /// descendant of this element, since the image is a snapshot of the whole subtree.
    pub(crate) fn invalidate_cached_serialized_subtree_and_rasterization_result(
        &self,
        no_gc: &NoGC,
    ) {
        let owner_window = self.owner_window();
        owner_window
            .image_cache()
            .evict_rasterized_image(&self.uuid);
        let cached_url = match &*self.cached_serialized_data_url.borrow() {
            Some(Ok(serialized)) => Some(serialized.url.clone()),
            Some(Err(())) | None => None,
        };
        if let Some(url) = cached_url {
            owner_window.layout_mut().remove_cached_image(&url);
            owner_window.image_cache().evict_completed_image(
                &url,
                owner_window.origin().immutable(),
                &None,
            );
        }

        *self.cached_serialized_data_url.borrow_mut() = None;
        self.upcast::<Node>().dirty(no_gc, NodeDamage::Other);
    }

    /// <https://www.w3.org/TR/SVG11/coords.html#ViewBoxAttribute>
    pub fn ratio_from_view_box(&self, view_box: Option<&DOMString>) -> Option<f32> {
        let view_box = view_box?;

        let view_box_str = view_box.str();
        let mut iter = view_box_str
            .split(|c| char_is_whitespace(c) || c == ',')
            .filter(|part| !part.is_empty());
        let _min_x = iter.next().and_then(|string| parse_double(string).ok())?;
        let _min_y = iter.next().and_then(|string| parse_double(string).ok())?;

        let width = iter.next().and_then(|string| parse_double(string).ok())?;
        if width == 0f64 {
            return None;
        }
        let height = iter.next().and_then(|string| parse_double(string).ok())?;
        if height == 0f64 {
            return None;
        }
        if width < 0f64 || height < 0f64 {
            Console::error_to_console(
                &self.global(),
                "ViewBox does not have valid dimension".into(),
            );
            return None;
        }

        if iter.next().is_none() {
            Some(width as f32 / height as f32)
        } else {
            None
        }
    }
}

impl<'dom> LayoutDom<'dom, SVGSVGElement> {
    pub(crate) fn data(self) -> SVGElementData<'dom> {
        let svg_id = self.unsafe_get().uuid;
        let element = self.upcast::<Element>();
        let width = element.get_attr_for_layout(&ns!(), &local_name!("width"));
        let height = element.get_attr_for_layout(&ns!(), &local_name!("height"));
        // Read the ratio from the live `viewBox` attribute instead of caching it when the
        // attribute is set: `Node::clone` copies attributes without going through
        // `parse_plain_attribute` (see `copy_all_attributes_to_other_element`), so an
        // `<svg>` built from a `<template>` (Alpine's `x-if`/`x-for`, etc.) used to report
        // no `viewBox`, and layout drew its natural size instead of the CSS box, clipping
        // the icon. Reading the attribute also follows `removeAttribute("viewBox")`.
        let view_box_ratio = element
            .get_attr_val_for_layout(&ns!(), &local_name!("viewBox"))
            .and_then(parsed_view_box_ratio);
        let source = self
            .unsafe_get()
            .cached_serialized_data_url
            .borrow()
            .clone()
            .map(|result| result.map(|serialized| serialized.url));
        SVGElementData {
            source,
            width,
            height,
            view_box_ratio,
            svg_id,
        }
    }
}

impl VirtualMethods for SVGSVGElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<SVGGraphicsElement>() as &dyn VirtualMethods)
    }

    fn attribute_mutated(
        &self,
        cx: &mut js::context::JSContext,
        attr: AttrRef<'_>,
        mutation: AttributeMutation,
    ) {
        self.super_type()
            .unwrap()
            .attribute_mutated(cx, attr, mutation);

        self.invalidate_cached_serialized_subtree_and_rasterization_result(cx.no_gc());
    }

    fn attribute_affects_presentational_hints(&self, attr: AttrRef<'_>) -> bool {
        match attr.local_name() {
            &local_name!("width") | &local_name!("height") => true,
            _ => self
                .super_type()
                .unwrap()
                .attribute_affects_presentational_hints(attr),
        }
    }

    fn parse_plain_attribute(&self, name: &LocalName, value: DOMString) -> AttrValue {
        match *name {
            local_name!("width") | local_name!("height") => {
                let value = &value.str();
                let parser = &mut Parser::new(value);
                let doc = self.owner_document();
                let url = doc.url().into_url().into();
                let context = ParserContext::new(
                    Origin::Author,
                    &url,
                    None,
                    ParsingMode::ALLOW_UNITLESS_LENGTH,
                    doc.quirks_mode(),
                    /* namespaces = */ Default::default(),
                    None,
                    None,
                    /* attr_taint = */ Default::default(),
                );
                let val = LengthPercentage::parse_quirky(
                    &context,
                    parser,
                    style::values::specified::AllowQuirks::Always,
                );
                AttrValue::LengthPercentage(value.to_string(), val.ok())
            },

            local_name!("viewBox") => {
                // The ratio itself is read from the live attribute in `LayoutDom::data`;
                // this call only keeps the diagnostic for a malformed size.
                let _ = self.ratio_from_view_box(Some(&value));
                self.super_type()
                    .unwrap()
                    .parse_plain_attribute(name, value)
            },
            _ => self
                .super_type()
                .unwrap()
                .parse_plain_attribute(name, value),
        }
    }

    fn children_changed(&self, cx: &mut JSContext, mutation: &ChildrenMutation) {
        if let Some(super_type) = self.super_type() {
            super_type.children_changed(cx, mutation);
        }

        self.invalidate_cached_serialized_subtree_and_rasterization_result(cx.no_gc());
    }

    fn unbind_from_tree(&self, cx: &mut js::context::JSContext, context: &UnbindContext<'_>) {
        if let Some(s) = self.super_type() {
            s.unbind_from_tree(cx, context);
        }

        self.invalidate_cached_serialized_subtree_and_rasterization_result(cx.no_gc());
    }
}

#[cfg(test)]
mod tests {
    use super::is_xml_attribute_name;

    #[test]
    fn xml_attribute_names_keep_plain_html_attributes() {
        assert!(is_xml_attribute_name("aria-label"));
        assert!(is_xml_attribute_name("viewBox"));
        assert!(is_xml_attribute_name("x-cloak"));
        assert!(is_xml_attribute_name("x-data"));
        assert!(is_xml_attribute_name("x-show"));
        assert!(is_xml_attribute_name("data-foo.bar"));
        assert!(is_xml_attribute_name("ação"));
    }

    #[test]
    fn xml_attribute_names_reject_framework_bindings() {
        // Valid HTML attribute names that the XML parser for the serialized `<svg>` image
        // rejects: the serializer writes them verbatim, with an unbound or empty prefix.
        assert!(!is_xml_attribute_name(":aria-label"));
        assert!(!is_xml_attribute_name(":class"));
        assert!(!is_xml_attribute_name("x-bind:class"));
        assert!(!is_xml_attribute_name("x-on:click"));
        assert!(!is_xml_attribute_name("xml:space"));
        assert!(!is_xml_attribute_name("@click"));
        assert!(!is_xml_attribute_name("@click.prevent"));
    }

    #[test]
    fn xml_attribute_names_reject_invalid_xml_names() {
        assert!(!is_xml_attribute_name(""));
        assert!(!is_xml_attribute_name("1abc"));
        assert!(!is_xml_attribute_name("-leading-dash"));
        assert!(!is_xml_attribute_name("has space"));
        assert!(!is_xml_attribute_name("a:b:c"));
        assert!(!is_xml_attribute_name("foo$bar"));
    }
}
