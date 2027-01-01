/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://drafts.csswg.org/web-animations-1/#animation

// Fork (timpim): exposed without the `dom_web_animations_enabled` preference
// (see Animatable.webidl). The members below are implemented in
// components/script/dom/animations/animation.rs. `finished`, `ready`,
// `replaceState`, `onremove`, `persist()` and `commitStyles()` are still
// missing.
[Exposed=Window]
interface Animation : EventTarget {
  constructor(optional AnimationEffect? effect = null,
              optional AnimationTimeline? timeline);
           attribute DOMString                id;
           attribute AnimationEffect?         effect;
           attribute AnimationTimeline?       timeline;
           attribute double?                  startTime;
  [Throws] attribute double?                  currentTime;
           attribute double                   playbackRate;
  readonly attribute AnimationPlayState       playState;
  readonly attribute boolean                  pending;
           attribute EventHandler             onfinish;
           attribute EventHandler             oncancel;
  undefined cancel();
  [Throws] undefined finish();
  [Throws] undefined play();
  [Throws] undefined pause();
  undefined updatePlaybackRate(double playbackRate);
  [Throws] undefined reverse();
};

// https://drafts.csswg.org/web-animations-1/#the-animationplaystate-enumeration
enum AnimationPlayState { "idle", "running", "paused", "finished" };
