/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use script_bindings::str::DOMString;

use crate::dom::animation::Animation;
use crate::dom::bindings::codegen::Bindings::CSSAnimationBinding::CSSAnimationMethods;

/// <https://drafts.csswg.org/css-animations-2/#the-cssanimation-interface>
///
/// Fork (timpim): CSS animations are run by the style system and are not
/// represented by `CSSAnimation` objects yet. The interface exists so that
/// feature detection (`animation instanceof CSSAnimation`) works instead of
/// throwing a ReferenceError.
#[dom_struct]
pub(crate) struct CSSAnimation {
    animation: Animation,
}

impl CSSAnimationMethods<crate::DomTypeHolder> for CSSAnimation {
    /// <https://drafts.csswg.org/css-animations-2/#dom-cssanimation-animationname>
    fn AnimationName(&self) -> DOMString {
        DOMString::new()
    }
}
