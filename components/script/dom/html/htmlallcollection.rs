/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::{JSContext, NoGC};
use script_bindings::domstring::TracedDOMString;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::HTMLAllCollectionBinding::HTMLAllCollectionMethods;
use crate::dom::bindings::codegen::Bindings::HTMLCollectionBinding::HTMLCollectionMethods;
use crate::dom::bindings::codegen::UnionTypes::HTMLCollectionOrElement;
use crate::dom::bindings::inheritance::{Castable, ElementTypeId, HTMLElementTypeId, NodeTypeId};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::element::Element;
use crate::dom::html::htmlcollection::{CollectionFilter, HTMLCollection};
use crate::dom::node::Node;
use crate::dom::window::Window;

/// The "all"-named elements, whose `name` content attribute contributes to the named
/// properties of an `HTMLAllCollection`.
///
/// <https://html.spec.whatwg.org/multipage/infrastructure.html#the-htmlallcollection-interface>
fn is_all_named_element(elem: &Element) -> bool {
    matches!(
        elem.upcast::<Node>().type_id(),
        NodeTypeId::Element(ElementTypeId::HTMLElement(
            HTMLElementTypeId::HTMLAnchorElement |
                HTMLElementTypeId::HTMLButtonElement |
                HTMLElementTypeId::HTMLEmbedElement |
                HTMLElementTypeId::HTMLFormElement |
                HTMLElementTypeId::HTMLFrameElement |
                HTMLElementTypeId::HTMLFrameSetElement |
                HTMLElementTypeId::HTMLIFrameElement |
                HTMLElementTypeId::HTMLImageElement |
                HTMLElementTypeId::HTMLInputElement |
                HTMLElementTypeId::HTMLMapElement |
                HTMLElementTypeId::HTMLMetaElement |
                HTMLElementTypeId::HTMLObjectElement |
                HTMLElementTypeId::HTMLSelectElement |
                HTMLElementTypeId::HTMLTextAreaElement
        ))
    )
}

/// Returns the index if `string` is an "array index property name", i.e. the canonical
/// decimal representation of an integer in the range 0 to 2^32 - 2.
///
/// <https://webidl.spec.whatwg.org/#array-index>
fn array_index_from_str(string: &str) -> Option<u32> {
    if string == "0" {
        return Some(0);
    }
    if string.is_empty() || string.starts_with('0') || !string.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let index: u32 = string.parse().ok()?;
    // 2^32 - 1 is not a valid array index.
    (index < u32::MAX).then_some(index)
}

/// Filter matching the elements with an ID equal to `name` and the "all"-named elements
/// with a name attribute equal to `name`.
#[derive(JSTraceable, MallocSizeOf)]
struct AllNamedFilter {
    #[no_trace]
    name: Atom,
}

impl CollectionFilter for AllNamedFilter {
    fn filter(&self, elem: &Element, _root: &Node) -> bool {
        elem.get_id().is_some_and(|id| id == self.name) ||
            (is_all_named_element(elem) && elem.get_name().is_some_and(|name| name == self.name))
    }
}

/// <https://html.spec.whatwg.org/multipage/infrastructure.html#the-htmlallcollection-interface>
#[dom_struct]
pub(crate) struct HTMLAllCollection {
    reflector_: Reflector,
    collection: Dom<HTMLCollection>,
}

impl HTMLAllCollection {
    fn new_inherited(collection: Dom<HTMLCollection>) -> HTMLAllCollection {
        HTMLAllCollection {
            reflector_: Reflector::new(),
            collection,
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        root: &Node,
    ) -> DomRoot<HTMLAllCollection> {
        #[derive(JSTraceable, MallocSizeOf)]
        struct AllFilter;
        impl CollectionFilter for AllFilter {
            fn filter(&self, _elem: &Element, _root: &Node) -> bool {
                true
            }
        }
        let collection = HTMLCollection::create(cx, window, root, Box::new(AllFilter));
        reflect_dom_object(
            cx,
            Box::new(HTMLAllCollection::new_inherited(Dom::from_ref(&collection))),
            window,
        )
    }
}

impl HTMLAllCollectionMethods<crate::DomTypeHolder> for HTMLAllCollection {
    /// <https://html.spec.whatwg.org/multipage/infrastructure.html#dom-htmlallcollection-length>
    fn Length(&self, cx: &JSContext) -> u32 {
        self.collection.Length(cx)
    }

    /// <https://html.spec.whatwg.org/multipage/infrastructure.html#dom-htmlallcollection-item>
    fn Item(
        &self,
        cx: &mut JSContext,
        name_or_index: Option<DOMString>,
    ) -> Option<HTMLCollectionOrElement> {
        // Step 1. If nameOrIndex was not provided, return null.
        let name_or_index = name_or_index?;
        // Step 2. Return the result of getting the "all"-indexed or named element(s)
        // from this given nameOrIndex.
        if let Some(index) = array_index_from_str(&name_or_index.str()) {
            return self
                .IndexedGetter(cx, index)
                .map(HTMLCollectionOrElement::Element);
        }
        self.NamedItem(cx, name_or_index)
    }

    /// The `[[Call]]` internal method of an `HTMLAllCollection`: calling the
    /// collection as a function returns the result of calling its `item()`
    /// method with the first argument as `nameOrIndex`, if any.
    ///
    /// <https://html.spec.whatwg.org/multipage/infrastructure.html#the-htmlallcollection-interface>
    fn LegacyCaller(
        &self,
        cx: &mut JSContext,
        name_or_index: Option<DOMString>,
    ) -> Option<HTMLCollectionOrElement> {
        self.Item(cx, name_or_index)
    }

    /// <https://html.spec.whatwg.org/multipage/infrastructure.html#dom-htmlallcollection-nameditem>
    fn NamedItem(&self, cx: &mut JSContext, name: DOMString) -> Option<HTMLCollectionOrElement> {
        // Step 1. If name is the empty string, return null.
        if name.is_empty() {
            return None;
        }
        let name = Atom::from(name);

        // Step 2. Let subCollection be an HTMLCollection rooted at the same Document as
        // collection, whose filter matches the "all"-named elements with a name attribute
        // equal to name and the elements with an ID equal to name.
        {
            let mut elements = self
                .collection
                .elements_iter(cx.no_gc())
                .filter(|elem| {
                    elem.get_id().is_some_and(|id| id == name) ||
                        (is_all_named_element(elem) &&
                            elem.get_name().is_some_and(|name_| name_ == name))
                })
                .peekable();

            // Step 3. If subCollection has exactly one element, return that element;
            // if it is empty, return null.
            let Some(first) = elements.next() else {
                return None;
            };
            if elements.peek().is_none() {
                return Some(HTMLCollectionOrElement::Element(first.as_rooted()));
            }
        }

        // Step 4. Otherwise, return subCollection.
        let global = self.global();
        let window = global.as_window();
        let root = self.collection.root_node();
        let sub_collection =
            HTMLCollection::create(cx, window, &root, Box::new(AllNamedFilter { name }));
        Some(HTMLCollectionOrElement::HTMLCollection(sub_collection))
    }

    /// <https://html.spec.whatwg.org/multipage/infrastructure.html#dom-htmlallcollection-item>
    fn IndexedGetter(&self, cx: &JSContext, index: u32) -> Option<DomRoot<Element>> {
        self.collection.IndexedGetter(cx, index)
    }

    /// <https://html.spec.whatwg.org/multipage/infrastructure.html#dom-htmlallcollection-nameditem>
    fn NamedGetter(&self, cx: &mut JSContext, name: DOMString) -> Option<HTMLCollectionOrElement> {
        self.NamedItem(cx, name)
    }

    /// <https://html.spec.whatwg.org/multipage/infrastructure.html#the-htmlallcollection-interface:supported-property-names>
    fn SupportedPropertyNames(&self, no_gc: &NoGC) -> Vec<DOMString> {
        // The supported property names consist of the non-empty values of all the id
        // attributes of all the elements represented by the collection, and the
        // non-empty values of all the name attributes of all the "all"-named elements
        // represented by the collection, in tree order, ignoring later duplicates, with
        // the id of an element preceding its name if it contributes both, they differ
        // from each other, and neither is the duplicate of an earlier entry.
        let mut result = vec![];
        for elem in self.collection.elements_iter(no_gc) {
            if let Some(id_atom) = elem.get_id() &&
                !id_atom.is_empty()
            {
                let id = TracedDOMString::from(id_atom).root();
                if !result.contains(&id) {
                    result.push(id);
                }
            }
            if is_all_named_element(&elem) &&
                let Some(name_atom) = elem.get_name() &&
                !name_atom.is_empty()
            {
                let name = TracedDOMString::from(name_atom).root();
                if !result.contains(&name) {
                    result.push(name);
                }
            }
        }
        result
    }
}
