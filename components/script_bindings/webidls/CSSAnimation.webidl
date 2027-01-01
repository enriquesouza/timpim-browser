/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://drafts.csswg.org/css-animations-2/#the-cssanimation-interface
// Fork (timpim): CSS animations are still run by the style system without
// `CSSAnimation` objects behind them, but the interface is exposed so that
// `animation instanceof CSSAnimation` (used by pages and tests to tell CSS
// animations from script animations) does not throw a ReferenceError.
[Exposed=Window]
interface CSSAnimation : Animation {
  readonly attribute CSSOMString animationName;
};
