/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://drafts.csswg.org/css-transitions-2/#the-csstransition-interface
// Fork (timpim): CSS transitions are still run by the style system without
// `CSSTransition` objects behind them, but the interface is exposed so that
// `animation instanceof CSSTransition` does not throw a ReferenceError.
[Exposed=Window]
interface CSSTransition : Animation {
  readonly attribute CSSOMString transitionProperty;
};
