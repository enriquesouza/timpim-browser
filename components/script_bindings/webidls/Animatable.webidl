/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://drafts.csswg.org/web-animations-1/#the-animatable-interface-mixin

interface mixin Animatable {
    // Fork (timpim): not gated by `dom_web_animations_enabled` any more. The
    // UOL player (Svelte transitions) calls `element.animate()` and threw
    // `t.animate is not a function` while this method was hidden behind the
    // preference. The animation runs, fires `finish` and applies its keyframes
    // to the computed style of the target element (discretely; see
    // components/script/dom/animations/keyframeeffect.rs and
    // AnimationManager::update_script_animation_styles), and `getAnimations()`
    // returns the script animations that are current or in effect.
    Animation           animate(object? keyframes ,
                                optional (unrestricted double or KeyframeAnimationOptions) options = {});
    sequence<Animation> getAnimations(optional GetAnimationsOptions options = {});
};

dictionary KeyframeAnimationOptions : KeyframeEffectOptions {
    DOMString id = "";
    AnimationTimeline? timeline;
};

dictionary GetAnimationsOptions {
    boolean subtree = false;
    CSSOMString? pseudoElement = null;
};
