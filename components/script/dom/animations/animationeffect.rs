/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use cssparser::Parser;
use dom_struct::dom_struct;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::AnimationEffectBinding::{
    AnimationEffectMethods, ComputedEffectTiming, EffectTiming, FillMode, OptionalEffectTiming,
    PlaybackDirection,
};
use script_bindings::codegen::GenericBindings::WindowBinding::WindowMethods;
use script_bindings::error::{Error, Fallible};
use script_bindings::num::Finite;
use script_bindings::reflector::Reflector;
use script_bindings::root::{Dom, DomRoot};
use script_bindings::str::DOMString;
use style::bezier::Bezier;
use style::parser::Parse;
use style::stylesheets::CssRuleType;
use style::values::generics::easing::{BeforeFlag, StepPosition, TimingKeyword};
use style::values::specified::TimingFunction;
use style_traits::{ParsingMode, ToCss};

use crate::css::css::parser_context_for_document;
use crate::dom::Window;
use crate::dom::animation::Animation;
use crate::dom::bindings::codegen::Bindings::AnimationBinding::AnimationPlayState;
use crate::dom::bindings::codegen::UnionTypes::UnrestrictedDoubleOrString;
use crate::dom::bindings::root::MutNullableDom;

/// <https://drafts.csswg.org/web-animations-1/#animationeffect>
#[dom_struct]
pub(crate) struct AnimationEffect {
    reflector: Reflector,

    /// The window that this `AnimationEffect` was constructed in.
    window: Dom<Window>,

    /// The animation this effect is associated with, if any. The association is
    /// set by `Animation` when it calls the procedure to set the associated
    /// effect of an animation.
    associated_animation: MutNullableDom<Animation>,

    specified_timing_properties: DomRefCell<SpecifiedTimingProperties>,
}

#[derive(Clone, JSTraceable, MallocSizeOf)]
struct SpecifiedTimingProperties {
    /// <https://drafts.csswg.org/web-animations-1/#start-delay>
    start_delay: Finite<f64>,

    /// <https://drafts.csswg.org/web-animations-1/#end-delay>
    end_delay: Finite<f64>,

    /// <https://drafts.csswg.org/web-animations-1/#fill-mode>
    fill_mode: FillMode,

    /// <https://drafts.csswg.org/web-animations-1/#iteration-count>
    iteration_count: f64,

    /// <https://drafts.csswg.org/web-animations-1/#iteration-start>
    iteration_start: Finite<f64>,

    /// <https://drafts.csswg.org/web-animations-1/#iteration-duration>
    iteration_duration: IterationDurationOrAuto,

    /// <https://drafts.csswg.org/web-animations-1/#playback-direction>
    playback_direction: PlaybackDirection,

    /// <https://drafts.csswg.org/css-easing-2/#easing-function>
    #[no_trace]
    easing_function: TimingFunction,
}

/// The phase of an animation effect at a given local time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EffectPhase {
    Before,
    Active,
    After,
}

impl AnimationEffect {
    pub(crate) fn new_inherited(window: &Window) -> Self {
        Self {
            reflector: Reflector::new(),
            window: Dom::from_ref(window),
            associated_animation: Default::default(),
            // The default specified timing properties are the same as a missing
            // EffectTiming dictionary: a default of 0 would make an effect
            // created from a number (`element.animate(keyframes, 100)`) have an
            // iteration count of zero and so an end time of zero.
            specified_timing_properties: DomRefCell::new(SpecifiedTimingProperties {
                start_delay: Finite::wrap(0.0),
                end_delay: Finite::wrap(0.0),
                fill_mode: FillMode::Auto,
                iteration_count: 1.0,
                iteration_start: Finite::wrap(0.0),
                iteration_duration: IterationDurationOrAuto::Auto,
                playback_direction: PlaybackDirection::Normal,
                easing_function: TimingFunction::Keyword(TimingKeyword::Linear),
            }),
        }
    }

    pub(crate) fn window(&self) -> &Window {
        &self.window
    }

    /// The animation this effect is associated with, if any.
    pub(crate) fn associated_animation(&self) -> Option<DomRoot<Animation>> {
        self.associated_animation.get()
    }

    /// Sets the animation this effect is associated with. Called by `Animation`
    /// through the procedure to set the associated effect of an animation.
    pub(crate) fn set_associated_animation(&self, animation: Option<&Animation>) {
        self.associated_animation.set(animation);
    }

    /// <https://drafts.csswg.org/web-animations-1/#iteration-duration>
    pub(crate) fn iteration_duration_ms(&self) -> f64 {
        self.specified_timing_properties
            .borrow()
            .iteration_duration
            .computed_value()
    }

    /// <https://drafts.csswg.org/web-animations-1/#start-delay>
    pub(crate) fn start_delay_ms(&self) -> f64 {
        *self.specified_timing_properties.borrow().start_delay
    }

    /// <https://drafts.csswg.org/web-animations-1/#active-duration>
    pub(crate) fn active_duration_ms(&self) -> f64 {
        let duration = self.iteration_duration_ms();
        let iterations = self.specified_timing_properties.borrow().iteration_count;
        if duration == 0.0 || iterations == 0.0 {
            0.0
        } else if iterations.is_infinite() {
            f64::INFINITY
        } else {
            duration * iterations
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#end-time>
    ///
    /// The end time of this effect in milliseconds: its start delay plus its
    /// active duration (the iteration duration times the iteration count) plus
    /// its end delay, clamped to zero. Infinite if the iteration count is
    /// infinite.
    pub(crate) fn end_time_ms(&self) -> f64 {
        let timing = self.specified_timing_properties.borrow();
        let end_time = *timing.start_delay + self.active_duration_ms() + *timing.end_delay;
        if end_time > 0.0 { end_time } else { 0.0 }
    }

    /// <https://drafts.csswg.org/web-animations-1/#before-active-boundary-time>
    fn before_active_boundary_time_ms(&self) -> f64 {
        self.start_delay_ms().min(self.end_time_ms()).max(0.0)
    }

    /// <https://drafts.csswg.org/web-animations-1/#active-after-boundary-time>
    fn active_after_boundary_time_ms(&self) -> f64 {
        (self.start_delay_ms() + self.active_duration_ms())
            .min(self.end_time_ms())
            .max(0.0)
    }

    /// The phase of this effect at `local_time_ms` for an animation whose
    /// playback direction is given by `playback_rate`: the direction is
    /// "forwards" when the playback rate is not negative.
    fn phase_at(&self, local_time_ms: f64, playback_rate: f64) -> EffectPhase {
        let before_boundary = self.before_active_boundary_time_ms();
        let after_boundary = self.active_after_boundary_time_ms();
        let forwards = playback_rate >= 0.0;
        if local_time_ms < before_boundary || (!forwards && local_time_ms == before_boundary) {
            EffectPhase::Before
        } else if local_time_ms > after_boundary || (forwards && local_time_ms == after_boundary) {
            EffectPhase::After
        } else {
            EffectPhase::Active
        }
    }

    /// The computed (effective) fill mode: `auto` is treated as `none`.
    pub(crate) fn effective_fill_mode(&self) -> FillMode {
        match self.specified_timing_properties.borrow().fill_mode {
            FillMode::Auto => FillMode::None,
            fill_mode => fill_mode,
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#animation-effect-current>
    ///
    /// Whether this effect is "current" or "in effect" (and so the animation
    /// that owns it is relevant for `getAnimations()`). The timeline of script
    /// animations is always monotonically increasing, so the condition for
    /// non-monotonic timelines never applies.
    pub(crate) fn is_relevant_for_animation(&self, animation: &Animation) -> bool {
        let Some(local_time) = animation.current_time_ms() else {
            return false;
        };
        let playback_rate = animation.playback_rate();
        let phase = self.phase_at(local_time, playback_rate);
        let in_play = phase == EffectPhase::Active &&
            animation.play_state() != AnimationPlayState::Finished;
        let current = in_play ||
            (phase == EffectPhase::Before && playback_rate > 0.0) ||
            (phase == EffectPhase::After && playback_rate < 0.0);
        let fill_mode = self.effective_fill_mode();
        let in_effect = in_play ||
            (phase == EffectPhase::Before &&
                (fill_mode == FillMode::Backwards || fill_mode == FillMode::Both)) ||
            (phase == EffectPhase::After &&
                (fill_mode == FillMode::Forwards || fill_mode == FillMode::Both));
        current || in_effect
    }

    /// The iteration progress (0..=1) and current iteration index of this
    /// effect at `local_time_ms`, for an animation whose playback rate is
    /// `playback_rate`. Returns `None` when the effect produces no output (the
    /// effect is in the idle phase, or in a phase whose fill mode does not
    /// apply). The effect's easing function is applied to the directed
    /// progress, as the specification describes.
    pub(crate) fn iteration_progress(
        &self,
        local_time_ms: f64,
        playback_rate: f64,
    ) -> Option<(f64, f64)> {
        let timing = self.specified_timing_properties.borrow();
        let duration = timing.iteration_duration.computed_value();
        let iterations = timing.iteration_count;
        let start_delay = *timing.start_delay;
        let phase = self.phase_at(local_time_ms, playback_rate);
        let active_duration = self.active_duration_ms();
        let fill_mode = match timing.fill_mode {
            FillMode::Auto => FillMode::None,
            fill_mode => fill_mode,
        };
        let active_time = match phase {
            EffectPhase::Before => {
                if fill_mode == FillMode::Backwards || fill_mode == FillMode::Both {
                    (local_time_ms - start_delay).max(0.0)
                } else {
                    return None;
                }
            },
            EffectPhase::Active => local_time_ms - start_delay,
            EffectPhase::After => {
                if fill_mode == FillMode::Forwards || fill_mode == FillMode::Both {
                    (local_time_ms - start_delay).min(active_duration).max(0.0)
                } else {
                    return None;
                }
            },
        };

        let iteration_start = *timing.iteration_start;
        let overall_progress = if duration == 0.0 {
            if phase == EffectPhase::Before {
                0.0
            } else {
                iterations
            }
        } else {
            active_time / duration
        } + iteration_start;

        let mut simple_iteration_progress = if overall_progress.is_infinite() {
            iteration_start % 1.0
        } else {
            overall_progress % 1.0
        };
        if simple_iteration_progress == 0.0 &&
            (phase == EffectPhase::Active || phase == EffectPhase::After) &&
            active_time == active_duration &&
            iterations != 0.0
        {
            simple_iteration_progress = 1.0;
        }

        let current_iteration = if simple_iteration_progress == 1.0 {
            overall_progress.floor() - 1.0
        } else {
            overall_progress.floor()
        };

        let reverse = match &timing.playback_direction {
            PlaybackDirection::Normal => false,
            PlaybackDirection::Reverse => true,
            PlaybackDirection::Alternate => {
                !current_iteration.is_infinite() && current_iteration % 2.0 != 0.0
            },
            PlaybackDirection::Alternate_reverse => {
                !current_iteration.is_infinite() && (current_iteration + 1.0) % 2.0 != 0.0
            },
        };
        let directed_progress = if reverse {
            1.0 - simple_iteration_progress
        } else {
            simple_iteration_progress
        };
        // <https://drafts.csswg.org/web-animations-1/#transformed-progress>
        // The before flag is set when the current direction is forwards and the
        // effect is in the before phase, or when it is backwards and the effect
        // is in the after phase.
        let before_flag = if (phase == EffectPhase::Before && !reverse) ||
            (phase == EffectPhase::After && reverse)
        {
            BeforeFlag::Set
        } else {
            BeforeFlag::Unset
        };
        let transformed_progress =
            easing_output(&timing.easing_function, directed_progress, before_flag);
        Some((transformed_progress, current_iteration))
    }

    /// <https://drafts.csswg.org/web-animations-1/#update-the-timing-properties-of-an-animation-effect>
    pub(crate) fn update_the_timing_properties(
        &self,
        input: &OptionalEffectTiming,
    ) -> Fallible<()> {
        // Step 1. If the iterationStart member of input exists and is less than zero,
        // throw a TypeError and abort this procedure.
        if input
            .iterationStart
            .is_some_and(|iteration_start| *iteration_start < 0.0)
        {
            return Err(Error::Type(
                c"Negative values for iterationStart are not allowed".to_owned(),
            ));
        }

        // Step 2. If the iterations member of input exists, and is less than zero or is the value NaN,
        // throw a TypeError and abort this procedure.
        if input
            .iterations
            .is_some_and(|iterations| iterations < 0.0 || iterations.is_nan())
        {
            return Err(Error::Type(
                c"\"iterations\" must be a positive number".to_owned(),
            ));
        }

        // Step 3. If the duration member of input exists, and is less than zero, is the value NaN,
        // or is a string other than the lowercase auto, throw a TypeError and abort this procedure.
        let Ok(duration) = input
            .duration
            .as_ref()
            .map(|duration| match duration {
                UnrestrictedDoubleOrString::UnrestrictedDouble(double) => {
                    if *double < 0.0 || double.is_nan() {
                        Err(())
                    } else {
                        Ok(IterationDurationOrAuto::Duration(*double))
                    }
                },
                UnrestrictedDoubleOrString::String(string) => {
                    if string == "auto" {
                        Ok(IterationDurationOrAuto::Auto)
                    } else {
                        Err(())
                    }
                },
            })
            .transpose()
        else {
            return Err(Error::Type(
                c"\"duration\" must be a positive number".to_owned(),
            ));
        };

        // Step 4. If the easing member of input exists but cannot be parsed using the <easing-function> production [CSS-EASING-1],
        // throw a TypeError and abort this procedure.
        let Ok(easing) = input
            .easing
            .as_ref()
            .map(|easing| {
                let easing = easing.str();
                let mut parser = Parser::new(&easing);

                // None of these values should matter
                let document = self.window.Document();
                let urlextradata = document.url().into_url().into();
                let parser_context = parser_context_for_document(
                    &document,
                    CssRuleType::Style,
                    ParsingMode::DEFAULT,
                    &urlextradata,
                );
                TimingFunction::parse(&parser_context, &mut parser).map_err(|_| ())
            })
            .transpose()
        else {
            return Err(Error::Type(
                c"\"easing\" is not a valid timing function".to_owned(),
            ));
        };

        // Step 5. Assign each member that exists in input to the corresponding timing property of effect as follows:
        // delay → start delay
        {
            let mut specified_timing_properties = self.specified_timing_properties.borrow_mut();
            if let Some(start_delay) = input.delay {
                specified_timing_properties.start_delay = start_delay;
            }

            // endDelay → end delay
            if let Some(end_delay) = input.endDelay {
                specified_timing_properties.end_delay = end_delay;
            }

            // fill → fill mode
            if let Some(fill) = input.fill {
                specified_timing_properties.fill_mode = fill;
            }

            // iterationStart → iteration start
            if let Some(iteration_start) = input.iterationStart {
                specified_timing_properties.iteration_start = iteration_start;
            }

            // iterations → iteration count
            if let Some(iterations) = input.iterations {
                specified_timing_properties.iteration_count = iterations;
            }

            // duration → iteration duration
            if let Some(duration) = duration {
                specified_timing_properties.iteration_duration = duration;
            }

            // direction → playback direction
            if let Some(direction) = input.direction {
                specified_timing_properties.playback_direction = direction;
            }

            // easing → easing function
            if let Some(easing) = easing {
                specified_timing_properties.easing_function = easing;
            }
        }

        // Updating the timing can change whether the associated animation is
        // finished, how long it lasts, and whether it is relevant.
        if let Some(animation) = self.associated_animation.get() {
            animation.on_effect_changed();
        }
        Ok(())
    }
}

impl AnimationEffectMethods<crate::DomTypeHolder> for AnimationEffect {
    /// <https://drafts.csswg.org/web-animations-1/#dom-animationeffect-gettiming>
    fn GetTiming(&self) -> EffectTiming {
        // > Returns the specified timing properties for this animation effect.
        let specified_timing_properties = self.specified_timing_properties.borrow();
        EffectTiming {
            delay: specified_timing_properties.start_delay,
            direction: specified_timing_properties.playback_direction,
            duration: specified_timing_properties.iteration_duration.into(),
            easing: specified_timing_properties
                .easing_function
                .to_css_string()
                .into(),
            endDelay: specified_timing_properties.end_delay,
            fill: specified_timing_properties.fill_mode,
            iterationStart: specified_timing_properties.iteration_start,
            iterations: specified_timing_properties.iteration_count,
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animationeffect-getcomputedtiming>
    fn GetComputedTiming(&self) -> ComputedEffectTiming {
        // > Returns the calculated timing properties for this animation effect.
        let specified_timing_properties = self.specified_timing_properties.borrow();

        // > while getTiming() can return the string auto, getComputedTiming() must return a number
        // > corresponding to the calculated value of the iteration duration as defined in the description
        // > of the duration member of the EffectTiming interface.
        // > In this level of the specification, that simply means that an auto value is replaced by zero.
        let computed_duration = specified_timing_properties
            .iteration_duration
            .computed_value();

        // > likewise, while getTiming() can return the string auto, getComputedTiming() must return the
        // > specific FillMode used for timing calculations as defined in the description of the fill
        // > member of the EffectTiming interface.
        // > In this level of the specification, that simply means that an auto value is replaced by the none FillMode.
        let computed_fill_mode = if specified_timing_properties.fill_mode == FillMode::Auto {
            FillMode::None
        } else {
            specified_timing_properties.fill_mode
        };
        let end_time = self.end_time_ms();
        let active_duration = self.active_duration_ms();
        drop(specified_timing_properties);

        let animation = self.associated_animation.get();
        let local_time = animation
            .as_ref()
            .and_then(|animation| animation.current_time_ms());
        let playback_rate = animation
            .as_ref()
            .map_or(1.0, |animation| animation.playback_rate());
        // An unresolved value is represented as a present member whose value is
        // `null` (an `Option<Option<T>>` in the bindings).
        let (progress, current_iteration): (Option<Finite<f64>>, Option<f64>) =
            match local_time {
                Some(local_time) => match self.iteration_progress(local_time, playback_rate) {
                    Some((progress, iteration)) => {
                        let iteration = if iteration.is_infinite() {
                            f64::INFINITY
                        } else {
                            iteration
                        };
                        (Some(Finite::wrap(progress)), Some(iteration))
                    },
                    None => (None, None),
                },
                None => (None, None),
            };

        let specified_timing_properties = self.specified_timing_properties.borrow();
        ComputedEffectTiming {
            parent: EffectTiming {
                delay: specified_timing_properties.start_delay,
                direction: specified_timing_properties.playback_direction,
                duration: UnrestrictedDoubleOrString::UnrestrictedDouble(computed_duration),
                easing: specified_timing_properties
                    .easing_function
                    .to_css_string()
                    .into(),
                endDelay: specified_timing_properties.end_delay,
                fill: computed_fill_mode,
                iterationStart: specified_timing_properties.iteration_start,
                iterations: specified_timing_properties.iteration_count,
            },
            endTime: Some(end_time),
            activeDuration: Some(active_duration),
            localTime: Some(local_time.and_then(Finite::new)),
            progress: Some(progress),
            currentIteration: Some(current_iteration),
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animationeffect-updatetiming>
    fn UpdateTiming(&self, timing: &OptionalEffectTiming) -> Fallible<()> {
        // > Updates the specified timing properties of this animation effect by performing the procedure
        // > to update the timing properties of an animation effect passing the timing parameter as input.
        self.update_the_timing_properties(timing)
    }
}

/// Evaluates a specified easing function at `progress`, following
/// <https://drafts.csswg.org/css-easing-2/#easing-functions>.
///
/// Easing functions whose parameters cannot be resolved here (a calc()
/// expression) are treated as linear.
fn easing_output(easing: &TimingFunction, progress: f64, before_flag: BeforeFlag) -> f64 {
    fn bezier(progress: f64, x1: f32, y1: f32, x2: f32, y2: f32) -> f64 {
        Bezier::calculate_bezier_output(progress, 1e-6, x1, y1, x2, y2)
    }

    match easing {
        TimingFunction::Keyword(keyword) => match keyword {
            TimingKeyword::Linear => progress,
            TimingKeyword::Ease => bezier(progress, 0.25, 0.1, 0.25, 1.0),
            TimingKeyword::EaseIn => bezier(progress, 0.42, 0.0, 1.0, 1.0),
            TimingKeyword::EaseOut => bezier(progress, 0.0, 0.0, 0.58, 1.0),
            TimingKeyword::EaseInOut => bezier(progress, 0.42, 0.0, 0.58, 1.0),
        },
        TimingFunction::CubicBezier { x1, y1, x2, y2 } => {
            let (Some(x1), Some(y1), Some(x2), Some(y2)) =
                (x1.resolve(), y1.resolve(), x2.resolve(), y2.resolve())
            else {
                return progress;
            };
            bezier(progress, x1, y1, x2, y2)
        },
        TimingFunction::Steps(steps, position) => {
            let Some(steps) = steps.resolve() else {
                return progress;
            };
            let mut current_step = (progress * steps as f64).floor() as i32;
            if matches!(
                *position,
                StepPosition::Start | StepPosition::JumpStart | StepPosition::JumpBoth
            ) {
                current_step = current_step.checked_add(1).unwrap_or(current_step);
            }
            if before_flag == BeforeFlag::Set &&
                (progress * steps as f64).rem_euclid(1.0) < f64::EPSILON
            {
                current_step = current_step.checked_sub(1).unwrap_or(current_step);
            }
            if progress >= 0.0 && current_step < 0 {
                current_step = 0;
            }
            let jumps = if *position == StepPosition::JumpBoth {
                steps.checked_add(1).unwrap_or(steps)
            } else if *position == StepPosition::JumpNone {
                steps.checked_sub(1).unwrap_or(steps)
            } else {
                steps
            };
            if progress <= 1.0 && current_step > jumps {
                current_step = jumps;
            }
            (current_step as f64) / (jumps as f64)
        },
        TimingFunction::LinearFunction(function) => function.at(progress as f32) as f64,
    }
}

#[derive(Clone, Copy, Debug, JSTraceable, MallocSizeOf)]
enum IterationDurationOrAuto {
    Duration(f64),
    Auto,
}

impl IterationDurationOrAuto {
    fn computed_value(&self) -> f64 {
        match self {
            IterationDurationOrAuto::Auto => 0.0,
            IterationDurationOrAuto::Duration(double) => *double,
        }
    }
}

impl From<IterationDurationOrAuto> for UnrestrictedDoubleOrString {
    fn from(value: IterationDurationOrAuto) -> Self {
        match value {
            IterationDurationOrAuto::Auto => {
                UnrestrictedDoubleOrString::String(DOMString::from_static("auto"))
            },
            IterationDurationOrAuto::Duration(double) => {
                UnrestrictedDoubleOrString::UnrestrictedDouble(double)
            },
        }
    }
}
