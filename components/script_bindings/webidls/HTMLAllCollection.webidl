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
  // JSCLASS_EMULATES_UNDEFINED on the proxy JSClass (see wrap.rs). The [[Call]]
  // internal method is modeled as a legacycaller operation below: calling an
  // HTMLAllCollection as a function is equivalent to calling its item() method
  // with the first argument as nameOrIndex (or with no argument if none was
  // passed). codegen.py emits the proxy handler `call` and `isCallable` traps
  // for interfaces with a legacycaller operation.
  legacycaller (HTMLCollection or Element)? (optional DOMString nameOrIndex);
};
