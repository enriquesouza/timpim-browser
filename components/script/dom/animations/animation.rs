/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::DocumentBinding::DocumentMethods;
use script_bindings::codegen::GenericBindings::WindowBinding::WindowMethods;
use script_bindings::inheritance::Castable;
use script_bindings::num::Finite;
use script_bindings::reflector::reflect_dom_object_with_proto;
use script_bindings::root::DomRoot;
use script_bindings::str::DOMString;
use servo_config::pref;
use style::properties::PropertyDeclarationBlock;
use stylo_atoms::Atom;
use timers::{TimerEventRequest, TimerId};

use crate::dom::animationeffect::AnimationEffect;
use crate::dom::bindings::codegen::Bindings::AnimationBinding::{
    AnimationMethods, AnimationPlayState,
};
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::root::{Dom, MutNullableDom};
use crate::dom::element::Element;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::keyframeeffect::KeyframeEffect;
use crate::dom::types::{AnimationTimeline, DocumentTimeline};
use crate::dom::window::Window;
use crate::event_loop::script_thread::with_script_thread;

/// <https://drafts.csswg.org/web-animations-1/#animation>
///
/// Fork (timpim): a script `Animation` has real timing — `currentTime` follows
/// the document timeline, `playState` goes through `running`, `paused` and
/// `finished`, a `finish` event (and so `onfinish`) is fired when the end of
/// the associated effect is reached (driven by the animation frame loop and by
/// a timer, so that it happens even when the document is not asking for
/// animation frames), and the keyframes of a `KeyframeEffect` are applied to
/// the target element (see `KeyframeEffect::declarations_at_current_time` and
/// `AnimationManager::update_script_animation_styles`).
///
/// What it does not do yet: `finished`/`ready` promises, `replaceState`,
/// `onremove`, `persist()`, `commitStyles()`, and interpolation of keyframe
/// values (keyframes are applied discretely).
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
    /// it is paused or finished. Unresolved while it is running.
    hold_time: Cell<Option<f64>>,

    /// <https://drafts.csswg.org/web-animations-1/#playback-rate>
    playback_rate: Cell<f64>,

    /// <https://drafts.csswg.org/web-animations-1/#previous-current-time>
    ///
    /// The current time as of the last run of the procedure to update the
    /// finished state. Used to clamp the hold time when an animation reaches
    /// the end of its effect while playing.
    previous_current_time: Cell<Option<f64>>,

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
            previous_current_time: Cell::new(None),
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
        let previous_current_time = self.current_time_ms();
        self.timeline.set(timeline);
        // Keep the current time when the new timeline can express it.
        if let (Some(previous_current_time), Some(start_time)) =
            (previous_current_time, self.start_time.get())
        {
            if self.hold_time.get().is_none() {
                if let Some(timeline_time) = self.timeline_time_ms() {
                    let rate = self.playback_rate.get();
                    if rate != 0.0 {
                        self.start_time
                            .set(Some(timeline_time - previous_current_time / rate));
                    } else {
                        self.hold_time.set(Some(previous_current_time));
                        self.start_time.set(Some(start_time));
                    }
                }
            }
        }
        self.update_finished_state(false);
    }

    /// <https://drafts.csswg.org/web-animations-1/#animation-set-the-associated-effect-of-an-animation>
    fn set_the_associated_effect(&self, effect: Option<&AnimationEffect>) {
        if let Some(old_effect) = self.associated_effect.get() {
            old_effect.set_associated_animation(None);
        }
        self.associated_effect.set(effect);
        if let Some(effect) = effect {
            effect.set_associated_animation(Some(self));
        }
    }

    /// The current time of this animation's timeline, in milliseconds.
    ///
    /// This is the timeline's stored current time (the same value that
    /// `document.timeline.currentTime` returns), which the document advances
    /// once per animation frame, so that the timeline does not drift between
    /// two reads of the same task.
    fn timeline_time_ms(&self) -> Option<f64> {
        let timeline = self.timeline.get()?;
        Some(timeline.current_time_duration().as_seconds_f64() * 1000.0)
    }

    /// Advances the document timeline to the wall clock, unless the timeline is
    /// driven by a test (`layout_animations_test_enabled`). Used by the finish
    /// timer so that an animation can finish even when the document is not
    /// producing animation frames.
    fn update_timeline_from_clock(&self) {
        if pref!(layout_animations_test_enabled) {
            return;
        }
        if let Some(timeline) = self.timeline.get() {
            if let Some(document_timeline) = timeline.downcast::<DocumentTimeline>() {
                document_timeline.update(&self.window);
            }
        }
    }

    /// The end time of the associated effect, in milliseconds (zero when there
    /// is no associated effect).
    fn effect_end_time_ms(&self) -> f64 {
        self.associated_effect
            .get()
            .map_or(0.0, |effect| effect.end_time_ms())
    }

    /// <https://drafts.csswg.org/web-animations-1/#current-time>
    pub(crate) fn current_time_ms(&self) -> Option<f64> {
        if let Some(hold_time) = self.hold_time.get() {
            return Some(hold_time);
        }
        let start_time = self.start_time.get()?;
        let timeline_time = self.timeline_time_ms()?;
        Some(normalized_time(
            (timeline_time - start_time) * self.playback_rate.get(),
        ))
    }

    /// The current playback rate of this animation.
    pub(crate) fn playback_rate(&self) -> f64 {
        self.playback_rate.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#animation-play-state>
    pub(crate) fn play_state(&self) -> AnimationPlayState {
        let current_time = self.current_time_ms();
        if current_time.is_none() && self.start_time.get().is_none() {
            return AnimationPlayState::Idle;
        }
        if self.start_time.get().is_none() {
            return AnimationPlayState::Paused;
        }
        let Some(current_time) = current_time else {
            return AnimationPlayState::Idle;
        };
        let rate = self.playback_rate.get();
        let end_time = self.effect_end_time_ms();
        let finished = if rate > 0.0 {
            current_time >= end_time
        } else if rate < 0.0 {
            current_time <= 0.0
        } else {
            false
        };
        if finished {
            AnimationPlayState::Finished
        } else {
            AnimationPlayState::Running
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#update-an-animations-finished-state>
    ///
    /// This implementation has no pending play or pause tasks, so the checks
    /// for them are omitted.
    fn update_finished_state(&self, did_seek: bool) {
        let end_time = self.effect_end_time_ms();
        let rate = self.playback_rate.get();
        let start_time = self.start_time.get();
        let timeline_active = self.timeline_time_ms().is_some();

        // The unconstrained current time substitutes an unresolved hold time
        // for the current time when the update does not come from a seek.
        let unconstrained_current_time = if did_seek {
            self.current_time_ms()
        } else if self.hold_time.get().is_some() {
            match (start_time, self.timeline_time_ms()) {
                (Some(start_time), Some(timeline_time)) => Some(normalized_time(
                    (timeline_time - start_time) * rate,
                )),
                _ => None,
            }
        } else {
            self.current_time_ms()
        };

        if let (Some(unconstrained), Some(_)) = (unconstrained_current_time, start_time) {
            if rate > 0.0 && unconstrained >= end_time {
                let hold_time = if did_seek {
                    unconstrained
                } else {
                    self.previous_current_time
                        .get()
                        .map_or(end_time, |previous| previous.max(end_time))
                };
                self.hold_time.set(Some(hold_time));
            } else if rate < 0.0 && unconstrained <= 0.0 {
                let hold_time = if did_seek {
                    unconstrained
                } else {
                    self.previous_current_time
                        .get()
                        .map_or(0.0, |previous| previous.min(0.0))
                };
                self.hold_time.set(Some(hold_time));
            } else if rate != 0.0 && timeline_active {
                // Not finished: a running animation keeps its current time in
                // sync through its start time, not through a hold time.
                if did_seek {
                    if let (Some(hold_time), Some(timeline_time)) =
                        (self.hold_time.get(), self.timeline_time_ms())
                    {
                        self.start_time
                            .set(Some(timeline_time - hold_time / rate));
                    }
                }
                self.hold_time.set(None);
            }
        }

        self.previous_current_time.set(self.current_time_ms());

        if self.play_state() == AnimationPlayState::Finished {
            self.queue_finish_event();
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#animation-silently-set-the-current-time>
    fn silently_set_current_time(&self, seek_time: Option<f64>) {
        let Some(seek_time) = seek_time else {
            // An unresolved seek time makes the animation idle.
            self.start_time.set(None);
            self.hold_time.set(None);
            self.previous_current_time.set(None);
            return;
        };
        let timeline_time = self.timeline_time_ms();
        let rate = self.playback_rate.get();
        if self.hold_time.get().is_some() ||
            self.start_time.get().is_none() ||
            timeline_time.is_none() ||
            rate == 0.0
        {
            self.hold_time.set(Some(seek_time));
        } else if let Some(timeline_time) = timeline_time {
            self.start_time
                .set(Some(timeline_time - seek_time / rate));
        }
        self.previous_current_time.set(None);
    }

    /// <https://drafts.csswg.org/web-animations-1/#play-an-animation>
    fn play_internal(&self, auto_rewind: bool) -> Fallible<()> {
        let rate = self.playback_rate.get();
        let end_time = self.effect_end_time_ms();
        let current_time = self.current_time_ms();

        let mut seek_time = None;
        if auto_rewind {
            if rate >= 0.0 {
                if current_time.is_none_or(|time| time < 0.0 || time >= end_time) {
                    seek_time = Some(0.0);
                }
            } else if current_time.is_none_or(|time| time <= 0.0 || time > end_time) {
                if end_time.is_infinite() {
                    return Err(Error::InvalidState(Some(
                        "Cannot play an animation with an infinite effect end in reverse".to_owned(),
                    )));
                }
                seek_time = Some(end_time);
            }
        }
        if seek_time.is_none() && self.start_time.get().is_none() && current_time.is_none() {
            seek_time = Some(0.0);
        }

        if let Some(seek_time) = seek_time {
            if let Some(timeline_time) = self.timeline_time_ms() {
                if rate != 0.0 {
                    self.start_time
                        .set(Some(timeline_time - seek_time / rate));
                    self.hold_time.set(None);
                } else {
                    self.hold_time.set(Some(seek_time));
                    self.start_time.set(Some(timeline_time));
                }
            } else {
                self.hold_time.set(Some(seek_time));
                self.start_time.set(None);
            }
        } else if let Some(hold_time) = self.hold_time.get() {
            // Resume a paused animation from its hold time.
            if let Some(timeline_time) = self.timeline_time_ms() {
                if rate != 0.0 {
                    self.start_time
                        .set(Some(timeline_time - hold_time / rate));
                    self.hold_time.set(None);
                } else {
                    self.start_time.set(Some(timeline_time));
                }
            }
        }

        self.finish_event_sent.set(false);
        self.event_generation.set(self.event_generation.get() + 1);
        self.update_finished_state(false);
        self.schedule_finish_timer();
        self.register_with_animation_manager();
        Ok(())
    }

    /// <https://drafts.csswg.org/web-animations-1/#pause-an-animation>
    fn pause_internal(&self) -> Fallible<()> {
        if self.play_state() == AnimationPlayState::Paused {
            return Ok(());
        }
        let rate = self.playback_rate.get();
        let hold_time = match self.current_time_ms() {
            Some(current_time) => current_time,
            None => {
                if rate >= 0.0 {
                    0.0
                } else {
                    let end_time = self.effect_end_time_ms();
                    if end_time.is_infinite() {
                        return Err(Error::InvalidState(Some(
                            "Cannot pause an animation with an infinite effect end in reverse"
                                .to_owned(),
                        )));
                    }
                    end_time
                }
            },
        };
        self.hold_time.set(Some(hold_time));
        self.start_time.set(None);
        self.previous_current_time.set(Some(hold_time));
        self.finish_event_sent.set(false);
        self.event_generation.set(self.event_generation.get() + 1);
        self.cancel_finish_timer();
        Ok(())
    }

    /// <https://drafts.csswg.org/web-animations-1/#cancel-an-animation>
    fn cancel_internal(&self) {
        if self.start_time.get().is_none() && self.hold_time.get().is_none() {
            return;
        }
        self.start_time.set(None);
        self.hold_time.set(None);
        self.previous_current_time.set(None);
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
    fn finish_internal(&self) -> Fallible<()> {
        let rate = self.playback_rate.get();
        let end_time = self.effect_end_time_ms();
        if rate == 0.0 || (rate > 0.0 && end_time.is_infinite()) {
            return Err(Error::InvalidState(Some(
                "Cannot finish an animation with a zero playback rate or an infinite effect end"
                    .to_owned(),
            )));
        }
        let limit = if rate > 0.0 { end_time } else { 0.0 };
        self.silently_set_current_time(Some(limit));
        if self.start_time.get().is_none() {
            if let Some(timeline_time) = self.timeline_time_ms() {
                self.start_time
                    .set(Some(timeline_time - limit / rate));
            }
        }
        self.finish_event_sent.set(false);
        self.cancel_finish_timer();
        self.event_generation.set(self.event_generation.get() + 1);
        self.update_finished_state(true);
        self.register_with_animation_manager();
        Ok(())
    }

    /// <https://drafts.csswg.org/web-animations-1/#reverse-an-animation>
    fn reverse_internal(&self) -> Fallible<()> {
        if self.timeline.get().is_none() {
            return Err(Error::InvalidState(Some(
                "Cannot reverse an animation without a timeline".to_owned(),
            )));
        }
        let rate = self.playback_rate.get();
        // An additive inverse of zero is kept as zero (not `-0.0`).
        let new_rate = if rate == 0.0 { 0.0 } else { -rate };
        let end_time = self.effect_end_time_ms();
        let current_time = self.current_time_ms();

        let mut seek_time = None;
        if new_rate >= 0.0 {
            if current_time.is_none_or(|time| time < 0.0 || time >= end_time) {
                seek_time = Some(0.0);
            }
        } else if current_time.is_none_or(|time| time <= 0.0 || time > end_time) {
            if end_time.is_infinite() {
                return Err(Error::InvalidState(Some(
                    "Cannot reverse an animation with an infinite effect end".to_owned(),
                )));
            }
            seek_time = Some(end_time);
        }
        if seek_time.is_none() && self.start_time.get().is_none() && current_time.is_none() {
            seek_time = Some(0.0);
        }

        self.playback_rate.set(new_rate);
        if let Some(seek_time) = seek_time {
            if let Some(timeline_time) = self.timeline_time_ms() {
                if new_rate != 0.0 {
                    self.start_time
                        .set(Some(timeline_time - seek_time / new_rate));
                    self.hold_time.set(None);
                } else {
                    self.hold_time.set(Some(seek_time));
                    self.start_time.set(Some(timeline_time));
                }
            } else {
                self.hold_time.set(Some(seek_time));
                self.start_time.set(None);
            }
        } else if let Some(hold_time) = self.hold_time.get() {
            if let Some(timeline_time) = self.timeline_time_ms() {
                if new_rate != 0.0 {
                    self.start_time
                        .set(Some(timeline_time - hold_time / new_rate));
                    self.hold_time.set(None);
                }
            }
        }

        self.finish_event_sent.set(false);
        self.event_generation.set(self.event_generation.get() + 1);
        self.update_finished_state(false);
        self.schedule_finish_timer();
        self.register_with_animation_manager();
        Ok(())
    }

    /// <https://drafts.csswg.org/web-animations-1/#set-the-playback-rate>
    fn set_playback_rate_internal(&self, new_rate: f64) {
        if !new_rate.is_finite() {
            return;
        }
        let previous_time = self.current_time_ms();
        self.playback_rate.set(new_rate);
        if let Some(previous_time) = previous_time {
            self.silently_set_current_time(Some(previous_time));
        }
        self.update_finished_state(true);
        self.cancel_finish_timer();
        self.schedule_finish_timer();
    }

    /// <https://drafts.csswg.org/web-animations-1/#seamlessly-update-the-playback-rate>
    fn update_playback_rate_internal(&self, new_rate: f64) {
        if !new_rate.is_finite() {
            return;
        }
        let previous_play_state = self.play_state();
        match previous_play_state {
            AnimationPlayState::Idle | AnimationPlayState::Paused => {
                // The hold time keeps the current time where it is.
                self.playback_rate.set(new_rate);
            },
            AnimationPlayState::Finished => {
                let unconstrained_current_time = if self.hold_time.get().is_some() {
                    match (self.start_time.get(), self.timeline_time_ms()) {
                        (Some(start_time), Some(timeline_time)) => Some(normalized_time(
                            (timeline_time - start_time) * self.playback_rate.get(),
                        )),
                        _ => self.current_time_ms(),
                    }
                } else {
                    self.current_time_ms()
                };
                if let (Some(unconstrained), Some(timeline_time)) =
                    (unconstrained_current_time, self.timeline_time_ms())
                {
                    if new_rate == 0.0 {
                        self.start_time.set(Some(timeline_time));
                    } else {
                        self.start_time
                            .set(Some(timeline_time - unconstrained / new_rate));
                    }
                }
                self.playback_rate.set(new_rate);
                self.update_finished_state(false);
            },
            AnimationPlayState::Running => {
                let current_time = self.current_time_ms();
                self.playback_rate.set(new_rate);
                if let (Some(current_time), Some(timeline_time)) =
                    (current_time, self.timeline_time_ms())
                {
                    if new_rate == 0.0 {
                        self.hold_time.set(Some(current_time));
                        self.start_time.set(Some(timeline_time));
                    } else {
                        self.start_time
                            .set(Some(timeline_time - current_time / new_rate));
                        self.hold_time.set(None);
                    }
                }
                self.update_finished_state(false);
            },
        }
        self.cancel_finish_timer();
        if self.start_time.get().is_some() {
            self.schedule_finish_timer();
        }
    }

    /// Schedules a timer for the moment this animation reaches the end of its
    /// effect, so that the `finish` event is delivered even when the document
    /// is not asking for animation frames.
    fn schedule_finish_timer(&self) {
        self.cancel_finish_timer();
        // A test-driven timeline is advanced by the test harness, which ticks
        // the animation through the animation manager: no timer is needed and a
        // timer that fired without the timeline moving would loop forever.
        if pref!(layout_animations_test_enabled) {
            return;
        }
        if self.play_state() != AnimationPlayState::Running {
            return;
        }
        let Some(start_time) = self.start_time.get() else {
            return;
        };
        let Some(timeline_time) = self.timeline_time_ms() else {
            return;
        };
        let end_time = self.effect_end_time_ms();
        let rate = self.playback_rate.get();
        if rate == 0.0 {
            return;
        }
        let current_time = match self.hold_time.get() {
            Some(hold_time) => hold_time,
            None => (timeline_time - start_time) * rate,
        };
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
        // The timeline is only advanced by animation frames, which may not be
        // running when nothing else keeps the page ticking.
        self.update_timeline_from_clock();
        self.update_finished_state(false);
        match self.play_state() {
            // `update_finished_state` above already queued the finish event
            // when the animation became finished.
            AnimationPlayState::Finished => {},
            // The timer may fire a little before the clock reaches the end
            // time; look again in that case. If the animation was paused or
            // cancelled in the meantime there is nothing left to do.
            // A timer cannot be scheduled from inside a timer callback (the
            // scheduler is borrowed while the callback runs), so look again
            // from a task.
            AnimationPlayState::Running => {
                if pref!(layout_animations_test_enabled) {
                    return;
                }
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

    /// Registers this animation with the document's animation manager, so that
    /// `getAnimations()` can find it, its keyframes are applied to the target
    /// element and the event loop keeps producing animation frames while it is
    /// running.
    fn register_with_animation_manager(&self) {
        self.window
            .Document()
            .animation_manager()
            .register_script_animation(self);
    }

    /// Called when something about the associated effect or the timeline
    /// changed (timing, keyframes or target): updates the finished state,
    /// reschedules the finish timer and makes sure the animation is tracked
    /// again by the document's animation manager.
    pub(crate) fn on_effect_changed(&self) {
        self.update_finished_state(false);
        self.cancel_finish_timer();
        if self.start_time.get().is_some() {
            self.schedule_finish_timer();
        }
        self.register_with_animation_manager();
    }

    /// Called by the animation manager once per animation frame.
    pub(crate) fn update_after_frame_tick(&self) {
        self.update_finished_state(false);
    }

    /// Whether this animation is "relevant" (should be returned by
    /// `getAnimations()`).
    pub(crate) fn is_relevant(&self) -> bool {
        let Some(effect) = self.associated_effect.get() else {
            return false;
        };
        effect.is_relevant_for_animation(self)
    }

    /// Whether this animation needs animation frames to advance its current
    /// time.
    pub(crate) fn needs_animation_tick(&self) -> bool {
        self.playback_rate.get() != 0.0 && self.play_state() == AnimationPlayState::Running
    }

    /// The element this animation's effect targets, if any.
    pub(crate) fn effect_target_element(&self) -> Option<DomRoot<Element>> {
        let effect = self.associated_effect.get()?;
        let keyframe_effect = effect.downcast::<KeyframeEffect>()?;
        keyframe_effect.target_element()
    }

    /// The keyframe declarations this animation currently applies to its
    /// target element, together with the target element. `None` when the
    /// animation has no target or its effect produces no output at its current
    /// time.
    pub(crate) fn current_keyframe_declarations(
        &self,
    ) -> Option<(DomRoot<Element>, PropertyDeclarationBlock)> {
        let effect = self.associated_effect.get()?;
        let keyframe_effect = effect.downcast::<KeyframeEffect>()?;
        let element = keyframe_effect.target_element()?;
        let declarations = keyframe_effect.declarations_at_current_time(self)?;
        Some((element, declarations))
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
            let _ = animation.play_internal(true);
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
        self.on_effect_changed();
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
        self.on_effect_changed();
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-starttime>
    fn GetStartTime(&self) -> Option<Finite<f64>> {
        self.start_time.get().and_then(|value| Finite::new(value))
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-starttime>
    fn SetStartTime(&self, value: Option<Finite<f64>>) {
        let new_start_time = value.map(|value| *value);
        self.finish_event_sent.set(false);
        self.event_generation.set(self.event_generation.get() + 1);
        self.cancel_finish_timer();
        let previous_current_time = self.current_time_ms();
        self.start_time.set(new_start_time);
        if new_start_time.is_some() {
            if self.playback_rate.get() != 0.0 {
                self.hold_time.set(None);
            }
        } else {
            // Unresolving the start time pauses the animation at its current
            // time.
            self.hold_time.set(previous_current_time);
        }
        self.update_finished_state(true);
        if self.start_time.get().is_some() {
            self.schedule_finish_timer();
        }
        self.register_with_animation_manager();
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-currenttime>
    fn GetCurrentTime(&self) -> Fallible<Option<Finite<f64>>> {
        Ok(self.current_time_ms().and_then(|value| Finite::new(value)))
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-currenttime>
    fn SetCurrentTime(&self, value: Option<Finite<f64>>) -> Fallible<()> {
        let seek_time = value.map(|value| *value);
        // <https://drafts.csswg.org/web-animations-1/#animation-silently-set-the-current-time>
        // > If seek time is an unresolved time value, then perform the following
        // > steps: If the current time is resolved, then throw a TypeError.
        if seek_time.is_none() && self.current_time_ms().is_some() {
            return Err(Error::Type(
                c"The current time of an animation that is not idle cannot be set to null"
                    .to_owned(),
            ));
        }
        self.finish_event_sent.set(false);
        self.event_generation.set(self.event_generation.get() + 1);
        self.cancel_finish_timer();
        self.silently_set_current_time(seek_time);
        self.update_finished_state(true);
        if seek_time.is_some() && self.play_state() != AnimationPlayState::Idle {
            self.schedule_finish_timer();
            self.register_with_animation_manager();
        }
        Ok(())
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-playbackrate>
    fn PlaybackRate(&self) -> Finite<f64> {
        Finite::wrap(self.playback_rate.get())
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-playbackrate>
    fn SetPlaybackRate(&self, value: Finite<f64>) {
        self.set_playback_rate_internal(*value);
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
    fn Finish(&self) -> Fallible<()> {
        self.finish_internal()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-play>
    fn Play(&self) -> Fallible<()> {
        self.play_internal(true)
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-pause>
    fn Pause(&self) -> Fallible<()> {
        self.pause_internal()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-updateplaybackrate>
    fn UpdatePlaybackRate(&self, playback_rate: Finite<f64>) {
        self.update_playback_rate_internal(*playback_rate);
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-reverse>
    fn Reverse(&self) -> Fallible<()> {
        self.reverse_internal()
    }
}

/// Returns `value` with negative zero normalized to positive zero, so that
/// `currentTime` never returns `-0` to script.
fn normalized_time(value: f64) -> f64 {
    if value == 0.0 { 0.0 } else { value }
}
