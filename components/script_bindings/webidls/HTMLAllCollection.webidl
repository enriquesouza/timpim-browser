/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://html.spec.whatwg.org/multipage/infrastructure.html#the-htmlallcollection-interface
[Exposed=Window, LegacyUnenumerableNamedProperties]
interface HTMLAllCollection {
  readonly attribute unsigned long length;
  getter Element (unsigned long index);
  getter (HTMLCollection or Element)? namedItem(DOMString name);
  (HTMLCollection or Element)? item(optional DOMString nameOrIndex);

  // Note: HTMLAllCollection objects have a custom [[Call]] internal method and an
  // [[IsHTMLDDA]] internal slot. The [[IsHTMLDDA]] slot is provided by
  // JSCLASS_EMULATES_UNDEFINED in the generated DOMJSClass (see CGDOMJSClass in
  // codegen.py); the [[Call]] internal method (legacycaller) is not supported by the
  // bindings codegen yet.
};
