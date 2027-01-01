/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use script_bindings::str::DOMString;

use crate::dom::animation::Animation;
use crate::dom::bindings::codegen::Bindings::CSSTransitionBinding::CSSTransitionMethods;

/// <https://drafts.csswg.org/css-transitions-2/#the-csstransition-interface>
///
/// Fork (timpim): CSS transitions are run by the style system and are not
/// represented by `CSSTransition` objects yet. The interface exists so that
/// feature detection (`animation instanceof CSSTransition`) works instead of
/// throwing a ReferenceError.
#[dom_struct]
pub(crate) struct CSSTransition {
    animation: Animation,
}

impl CSSTransitionMethods<crate::DomTypeHolder> for CSSTransition {
    /// <https://drafts.csswg.org/css-transitions-2/#dom-csstransition-transitionproperty>
    fn TransitionProperty(&self) -> DOMString {
        DOMString::new()
    }
}
