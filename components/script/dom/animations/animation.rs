/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::DocumentBinding::DocumentMethods;
use script_bindings::inheritance::Castable;
use script_bindings::num::Finite;
use script_bindings::reflector::reflect_dom_object_with_proto;
use script_bindings::root::DomRoot;
use script_bindings::str::DOMString;
use servo_base::cross_process_instant::CrossProcessInstant;
use servo_config::pref;
use stylo_atoms::Atom;
use time::Duration;
use timers::{TimerEventRequest, TimerId};

use crate::dom::animationeffect::AnimationEffect;
use crate::dom::bindings::codegen::Bindings::AnimationBinding::{
    AnimationMethods, AnimationPlayState,
};
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::root::{Dom, MutNullableDom};
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::types::{AnimationTimeline, DocumentTimeline};
use crate::dom::window::Window;
use crate::event_loop::script_thread::with_script_thread;

/// <https://drafts.csswg.org/web-animations-1/#animation>
///
/// Fork (timpim): a script `Animation` has real timing — `currentTime` follows
/// the document timeline, `playState` goes through `running`, `paused` and
/// `finished`, and a `finish` event (and so `onfinish`) is fired when the end
/// of the associated effect is reached, driven by a timer so that it happens
/// even when the document is not asking for animation frames.
///
/// What it does not do yet: the keyframes of the associated effect are not
/// applied to the style system (there is no `Animation` object in the style
/// system for script animations), so an animation runs and finishes without
/// changing how the element is painted.
#[dom_struct]
pub(crate) struct Animation {
    event_target: EventTarget,

    /// The window this animation was created in: its document's time origin is
    /// the clock `currentTime` is measured against, and events are dispatched
    /// through its task manager.
    window: Dom<Window>,

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-id>
    id: DomRefCell<DOMString>,

    /// <https://drafts.csswg.org/web-animations-1/#timeline>
    timeline: MutNullableDom<AnimationTimeline>,

    /// <https://drafts.csswg.org/web-animations-1/#animation-associated-effect>
    associated_effect: MutNullableDom<AnimationEffect>,

    /// <https://drafts.csswg.org/web-animations-1/#start-time>
    ///
    /// The timeline time, in milliseconds, at which the animation started.
    /// Unresolved while the animation is idle or paused.
    start_time: Cell<Option<f64>>,

    /// <https://drafts.csswg.org/web-animations-1/#hold-time>
    ///
    /// The current time, in milliseconds, at which the animation is held while
    /// it is paused. Unresolved while it is running.
    hold_time: Cell<Option<f64>>,

    /// <https://drafts.csswg.org/web-animations-1/#playback-rate>
    playback_rate: Cell<f64>,

    /// The timer that wakes this animation up when it reaches the end of its
    /// effect. See [`Animation::schedule_finish_timer`].
    #[no_trace]
    finish_timer_id: Cell<Option<TimerId>>,

    /// Whether the `finish` event of the current run was already queued.
    finish_event_sent: Cell<bool>,

    /// Bumped whenever a queued `finish` or `cancel` event becomes stale (the
    /// animation was cancelled, rewound, paused or finished again), so that a
    /// task queued before that does not fire it.
    event_generation: Cell<u64>,
}

impl Animation {
    pub(crate) fn new_inherited(window: &Window) -> Self {
        Self {
            event_target: EventTarget::new_inherited(),
            window: Dom::from_ref(window),
            id: DomRefCell::new(DOMString::new()),
            timeline: Default::default(),
            associated_effect: Default::default(),
            start_time: Cell::new(None),
            hold_time: Cell::new(None),
            playback_rate: Cell::new(1.0),
            finish_timer_id: Cell::new(None),
            finish_event_sent: Cell::new(false),
            event_generation: Cell::new(0),
        }
    }

    fn new_with_proto(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_proto(
            cx,
            Box::new(Self::new_inherited(window)),
            window.upcast::<GlobalScope>(),
            proto,
        )
    }

    pub(crate) fn new(cx: &mut JSContext, window: &Window) -> DomRoot<Self> {
        Self::new_with_proto(cx, window, None)
    }

    /// <https://drafts.csswg.org/web-animations-1/#animation-set-the-timeline-of-an-animation>
    fn set_the_timeline(&self, timeline: Option<&AnimationTimeline>) {
        // FIXME: Implement this fully: a running animation should be re-anchored
        // on the new timeline so that its current time does not change.
        self.timeline.set(timeline);
    }

    /// <https://drafts.csswg.org/web-animations-1/#animation-set-the-associated-effect-of-an-animation>
    fn set_the_associated_effect(&self, effect: Option<&AnimationEffect>) {
        // FIXME: Implement this fully
        self.associated_effect.set(effect);
    }

    /// The current time of this animation's timeline, in milliseconds, read
    /// from the clock. `None` when the animation has no timeline.
    fn timeline_time_ms(&self) -> Option<f64> {
        let timeline = self.timeline.get()?;
        // A test-driven timeline (`layout_animations_test_enabled`) is advanced
        // by the test harness, not by the wall clock.
        if pref!(layout_animations_test_enabled) {
            return Some(timeline.current_time_duration().as_seconds_f64() * 1000.0);
        }
        let origin_offset = timeline
            .downcast::<DocumentTimeline>()
            .map(|timeline| timeline.origin_offset())
            .unwrap_or(Duration::ZERO);
        let elapsed = CrossProcessInstant::now() - self.window.navigation_start() - origin_offset;
        Some(elapsed.as_seconds_f64() * 1000.0)
    }

    /// The end time of the associated effect, in milliseconds, if there is one.
    fn effect_end_time_ms(&self) -> Option<f64> {
        Some(self.associated_effect.get()?.end_time_ms())
    }

    /// <https://drafts.csswg.org/web-animations-1/#current-time>
    fn current_time_ms(&self) -> Option<f64> {
        if let Some(hold_time) = self.hold_time.get() {
            return Some(hold_time);
        }
        let start_time = self.start_time.get()?;
        let timeline_time = self.timeline_time_ms()?;
        Some((timeline_time - start_time) * self.playback_rate.get())
    }

    /// <https://drafts.csswg.org/web-animations-1/#animation-play-state>
    fn play_state(&self) -> AnimationPlayState {
        if self.start_time.get().is_none() {
            return if self.hold_time.get().is_some() {
                AnimationPlayState::Paused
            } else {
                AnimationPlayState::Idle
            };
        }
        let Some(current_time) = self.current_time_ms() else {
            return AnimationPlayState::Idle;
        };
        let Some(end_time) = self.effect_end_time_ms() else {
            return AnimationPlayState::Running;
        };
        let at_end = if self.playback_rate.get() >= 0.0 {
            current_time >= end_time
        } else {
            current_time <= 0.0
        };
        if at_end {
            AnimationPlayState::Finished
        } else {
            AnimationPlayState::Running
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#play-an-animation>
    fn play_internal(&self) {
        let rate = self.playback_rate.get();
        if rate == 0.0 {
            return;
        }
        let Some(timeline_time) = self.timeline_time_ms() else {
            return;
        };
        if let Some(hold_time) = self.hold_time.get() {
            // Resume from where the animation was paused.
            self.start_time.set(Some(timeline_time - hold_time / rate));
            self.hold_time.set(None);
        } else if self.start_time.get().is_none() {
            self.start_time.set(Some(timeline_time));
        } else if let (Some(current_time), Some(end_time)) =
            (self.current_time_ms(), self.effect_end_time_ms())
        {
            // Auto-rewind an animation which is already at its end.
            let at_end = if rate > 0.0 {
                current_time >= end_time
            } else {
                current_time <= 0.0
            };
            if at_end {
                self.start_time.set(Some(timeline_time));
            }
        }
        self.finish_event_sent.set(false);
        self.event_generation.set(self.event_generation.get() + 1);
        self.schedule_finish_timer();
    }

    /// <https://drafts.csswg.org/web-animations-1/#pause-an-animation>
    fn pause_internal(&self) {
        if self.start_time.get().is_some() {
            if let Some(current_time) = self.current_time_ms() {
                self.hold_time.set(Some(current_time));
            }
            self.start_time.set(None);
        }
        self.finish_event_sent.set(false);
        self.event_generation.set(self.event_generation.get() + 1);
        self.cancel_finish_timer();
    }

    /// <https://drafts.csswg.org/web-animations-1/#cancel-an-animation>
    fn cancel_internal(&self) {
        if self.start_time.get().is_none() && self.hold_time.get().is_none() {
            return;
        }
        self.start_time.set(None);
        self.hold_time.set(None);
        self.finish_event_sent.set(false);
        self.cancel_finish_timer();
        self.event_generation.set(self.event_generation.get() + 1);
        let generation = self.event_generation.get();
        let animation = Trusted::new(self);
        self.window
            .upcast::<GlobalScope>()
            .task_manager()
            .dom_manipulation_task_source()
            .queue(task!(fire_animation_cancel_event: move |cx| {
                let animation = animation.root();
                if animation.event_generation.get() != generation {
                    return;
                }
                animation.upcast::<EventTarget>().fire_event(cx, atom!("cancel"));
            }));
    }

    /// <https://drafts.csswg.org/web-animations-1/#finish-an-animation>
    fn finish_internal(&self) {
        let Some(end_time) = self.effect_end_time_ms() else {
            return;
        };
        if self.hold_time.get().is_some() {
            // A paused animation is finished by holding its end time.
            self.hold_time.set(Some(end_time));
        } else if let Some(timeline_time) = self.timeline_time_ms() {
            let rate = self.playback_rate.get();
            if rate == 0.0 {
                return;
            }
            self.start_time.set(Some(timeline_time - end_time / rate));
        } else {
            return;
        }
        self.finish_event_sent.set(false);
        self.cancel_finish_timer();
        self.event_generation.set(self.event_generation.get() + 1);
        if self.play_state() == AnimationPlayState::Finished {
            self.queue_finish_event();
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#reverse-an-animation>
    fn reverse_internal(&self) {
        let rate = self.playback_rate.get();
        if rate == 0.0 {
            return;
        }
        self.playback_rate.set(-rate);
        // Keep the current time where it is under the new (negative) rate.
        if let (Some(current_time), Some(timeline_time)) =
            (self.current_time_ms(), self.timeline_time_ms())
        {
            self.start_time
                .set(Some(timeline_time + current_time / rate));
            self.hold_time.set(None);
        }
        self.play_internal();
    }

    /// <https://drafts.csswg.org/web-animations-1/#update-an-animation-s-playback-rate>
    fn update_playback_rate_internal(&self, playback_rate: f64) {
        if !playback_rate.is_finite() {
            return;
        }
        let current_time = self.current_time_ms();
        self.playback_rate.set(playback_rate);
        if let (Some(current_time), Some(timeline_time)) = (current_time, self.timeline_time_ms()) {
            if self.start_time.get().is_some() && playback_rate != 0.0 {
                self.start_time
                    .set(Some(timeline_time - current_time / playback_rate));
            }
        }
        self.cancel_finish_timer();
        if self.start_time.get().is_some() {
            self.schedule_finish_timer();
        }
    }

    /// Schedules a timer for the moment this animation reaches the end of its
    /// effect, so that the `finish` event is delivered even when nothing else
    /// keeps the document ticking (a script animation does not register in the
    /// document's animation manager, which is what asks for animation frames).
    fn schedule_finish_timer(&self) {
        self.cancel_finish_timer();
        let Some(start_time) = self.start_time.get() else {
            return;
        };
        let Some(timeline_time) = self.timeline_time_ms() else {
            return;
        };
        let Some(end_time) = self.effect_end_time_ms() else {
            return;
        };
        let rate = self.playback_rate.get();
        if rate == 0.0 {
            return;
        }
        let current_time = (timeline_time - start_time) * rate;
        let remaining = if rate > 0.0 {
            end_time - current_time
        } else {
            current_time
        };
        if !remaining.is_finite() {
            // An infinite animation never finishes.
            return;
        }
        // A finite time can still be far too large for a timer (and for a
        // `Duration`); such an animation does not finish in practice either.
        let seconds = remaining / 1000.0 / rate.abs();
        let Ok(duration) = std::time::Duration::try_from_secs_f64(seconds.max(0.0)) else {
            return;
        };
        let animation = Trusted::new(self);
        with_script_thread(|script_thread| {
            let timer_id = script_thread.schedule_timer(TimerEventRequest {
                callback: Box::new(move || {
                    animation.root().finish_timer_fired();
                }),
                duration,
            });
            self.finish_timer_id.set(Some(timer_id));
        });
    }

    fn cancel_finish_timer(&self) {
        if let Some(timer_id) = self.finish_timer_id.take() {
            with_script_thread(|script_thread| script_thread.cancel_timer(timer_id));
        }
    }

    fn finish_timer_fired(&self) {
        self.finish_timer_id.set(None);
        match self.play_state() {
            AnimationPlayState::Finished => self.queue_finish_event(),
            // The timer may fire a little before the clock reaches the end
            // time; look again in that case. If the animation was paused or
            // cancelled in the meantime there is nothing left to do.
            // A timer cannot be scheduled from inside a timer callback (the
            // scheduler is borrowed while the callback runs), so look again
            // from a task.
            AnimationPlayState::Running => {
                let animation = Trusted::new(self);
                self.window
                    .upcast::<GlobalScope>()
                    .task_manager()
                    .dom_manipulation_task_source()
                    .queue(task!(reschedule_animation_finish_timer: move |_cx| {
                        animation.root().schedule_finish_timer();
                    }));
            },
            AnimationPlayState::Idle | AnimationPlayState::Paused => {},
        }
    }

    /// Queues a task that fires the `finish` event, once, if the animation is
    /// still finished when the task runs.
    fn queue_finish_event(&self) {
        if self.finish_event_sent.get() {
            return;
        }
        let generation = self.event_generation.get();
        let animation = Trusted::new(self);
        self.window
            .upcast::<GlobalScope>()
            .task_manager()
            .dom_manipulation_task_source()
            .queue(task!(fire_animation_finish_event: move |cx| {
                let animation = animation.root();
                if animation.event_generation.get() != generation ||
                    animation.finish_event_sent.get() ||
                    animation.play_state() != AnimationPlayState::Finished
                {
                    return;
                }
                animation.finish_event_sent.set(true);
                animation.upcast::<EventTarget>().fire_event(cx, Atom::from("finish"));
            }));
    }
}

impl AnimationMethods<crate::DomTypeHolder> for Animation {
    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-animation>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        effect: Option<&AnimationEffect>,
        timeline: Option<Option<&AnimationTimeline>>,
    ) -> DomRoot<Self> {
        // Step 1. Let animation be a new Animation object.
        let animation = Animation::new_with_proto(cx, window, proto);

        // Step 2. Run the procedure to set the timeline of an animation on animation passing timeline
        // as the new timeline; or, if the timeline argument is missing, passing the default document
        // timeline of the Document associated with the Window that is the current global object.
        if let Some(timeline) = timeline.flatten() {
            animation.set_the_timeline(Some(timeline));
        } else {
            let document = window.document_unrooted(cx.no_gc());
            let timeline = document.Timeline();
            animation.set_the_timeline(Some(timeline.upcast()));
        }

        // Step 3. Run the procedure to set the associated effect of an animation on animation passing
        // source as the new effect.
        animation.set_the_associated_effect(effect);

        // `Element.animate()` is the only caller of this constructor written in
        // Rust (see `Element::Animate`); it passes `None` as the prototype and
        // expects the animation to be playing, which is the step 6 that
        // `Element::Animate` leaves as a TODO. A JavaScript `new Animation()`
        // passes the new target's prototype; that animation stays idle until
        // `play()` is called, as the specification says.
        if proto.is_none() && effect.is_some() {
            animation.play_internal();
        }

        animation
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-id>
    fn Id(&self) -> DOMString {
        self.id.borrow().clone()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-id>
    fn SetId(&self, value: DOMString) {
        *self.id.borrow_mut() = value;
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-effect>
    fn GetEffect(&self) -> Option<DomRoot<AnimationEffect>> {
        self.associated_effect.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-effect>
    fn SetEffect(&self, effect: Option<&AnimationEffect>) {
        // > Setting this attribute updates the object’s associated effect using
        // > the procedure to set the associated effect of an animation.
        self.set_the_associated_effect(effect);
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-animation-effect-timeline-timeline>
    fn GetTimeline(&self) -> Option<DomRoot<AnimationTimeline>> {
        self.timeline.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-animation-effect-timeline-timeline>
    fn SetTimeline(&self, timeline: Option<&AnimationTimeline>) {
        // > Setting this attribute updates the object’s timeline using the procedure
        // > to set the timeline of an animation.
        self.set_the_timeline(timeline);
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-starttime>
    fn GetStartTime(&self) -> Option<Finite<f64>> {
        self.start_time.get().and_then(|value| Finite::new(value))
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-starttime>
    fn SetStartTime(&self, value: Option<Finite<f64>>) {
        self.finish_event_sent.set(false);
        self.event_generation.set(self.event_generation.get() + 1);
        self.cancel_finish_timer();
        match value {
            Some(start_time) => {
                self.start_time.set(Some(*start_time));
                self.hold_time.set(None);
                self.schedule_finish_timer();
            },
            None => {
                // Unresolving the start time pauses the animation at its current
                // time.
                if let Some(current_time) = self.current_time_ms() {
                    self.hold_time.set(Some(current_time));
                }
                self.start_time.set(None);
            },
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-currenttime>
    fn GetCurrentTime(&self) -> Option<Finite<f64>> {
        self.current_time_ms().and_then(|value| Finite::new(value))
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-currenttime>
    fn SetCurrentTime(&self, value: Option<Finite<f64>>) {
        self.finish_event_sent.set(false);
        self.event_generation.set(self.event_generation.get() + 1);
        self.cancel_finish_timer();
        let Some(current_time) = value else {
            // Setting the current time to null makes the animation idle.
            self.start_time.set(None);
            self.hold_time.set(None);
            return;
        };
        let current_time = *current_time;
        if self.hold_time.get().is_some() {
            self.hold_time.set(Some(current_time));
        } else if let Some(timeline_time) = self.timeline_time_ms() {
            let rate = self.playback_rate.get();
            if rate != 0.0 {
                self.start_time
                    .set(Some(timeline_time - current_time / rate));
            }
        } else {
            // Without a timeline there is nothing to anchor the time to: hold it.
            self.hold_time.set(Some(current_time));
        }
        if self.start_time.get().is_some() {
            self.schedule_finish_timer();
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-playbackrate>
    fn PlaybackRate(&self) -> Finite<f64> {
        Finite::wrap(self.playback_rate.get())
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-playbackrate>
    fn SetPlaybackRate(&self, value: Finite<f64>) {
        self.update_playback_rate_internal(*value);
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-playstate>
    fn PlayState(&self) -> AnimationPlayState {
        self.play_state()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-pending>
    fn Pending(&self) -> bool {
        // This implementation has no pending play or pause tasks: the state
        // changes synchronously.
        false
    }

    // https://drafts.csswg.org/web-animations-1/#handler-animation-onfinish
    event_handler!(finish, GetOnfinish, SetOnfinish);

    // https://drafts.csswg.org/web-animations-1/#handler-animation-oncancel
    event_handler!(cancel, GetOncancel, SetOncancel);

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-cancel>
    fn Cancel(&self) {
        self.cancel_internal();
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-finish>
    fn Finish(&self) {
        self.finish_internal();
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-play>
    fn Play(&self) {
        self.play_internal();
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-pause>
    fn Pause(&self) {
        self.pause_internal();
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-updateplaybackrate>
    fn UpdatePlaybackRate(&self, playback_rate: Finite<f64>) {
        self.update_playback_rate_internal(*playback_rate);
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-reverse>
    fn Reverse(&self) {
        self.reverse_internal();
    }
}
