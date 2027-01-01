/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The set of animations for a document.

#![cfg_attr(crown, allow(crown::jscontext_first_arg))]

use std::cell::Cell;
use std::sync::Arc;
use std::time::Duration;

use cssparser::ToCss;
use embedder_traits::{AnimationState as AnimationsPresentState, UntrustedNodeAddress};
use euclid::{Point2D, Rect, Size2D};
use js::context::{JSContext, NoGC};
use layout_api::{AnimatingImages, BoxAreaType};
use libc::c_void;
use paint_api::ImageUpdate;
use parking_lot::RwLock;
use rustc_hash::{FxHashMap, FxHashSet};
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::WindowBinding::WindowMethods;
use script_bindings::domstring::TracedDOMString;
use script_bindings::refcounted::Trusted;
use serde::{Deserialize, Serialize};
use servo_arc::Arc as ServoArc;
use servo_base::id::PipelineId;
use servo_constellation_traits::ScriptToConstellationMessage;
use style::animation::{
    Animation, AnimationSetKey, AnimationState, DocumentAnimationSet, ElementAnimationSet,
    KeyframesIterationState, Transition,
};
use style::dom::OpaqueNode;
use style::properties::{Importance, OwnedPropertyDeclarationId, PropertyDeclarationBlock, PropertyId};
use style::selector_parser::PseudoElement;
use style::shared_lock::Locked;
use style_traits::CSSPixel;
use stylo_atoms::Atom;
use timers::TimerId;

use crate::dom::NodeFlags;
use crate::dom::animation::Animation as ScriptAnimation;
use crate::dom::animationevent::AnimationEvent;
use crate::dom::bindings::codegen::Bindings::AnimationEventBinding::AnimationEventInit;
use crate::dom::bindings::codegen::Bindings::EventBinding::EventInit;
use crate::dom::bindings::codegen::Bindings::TransitionEventBinding::TransitionEventInit;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::bindings::trace::NoTrace;
use crate::dom::element::Element;
use crate::dom::event::Event;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::{Node, NodeDamage, NodeTraits, from_untrusted_node_address};
use crate::dom::transitionevent::TransitionEvent;
use crate::dom::window::Window;
use crate::event_loop::script_thread::with_script_thread;

/// The set of animations for a document.
#[derive(Default, JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct AnimationManager {
    /// The map of nodes to their animation states.
    #[no_trace]
    sets: DocumentAnimationSet,

    /// The set of [`AnimatingImages`] which is used to communicate the addition
    /// and removal of animating images from layout.
    #[no_trace]
    #[conditional_malloc_size_of]
    animating_images: Arc<RwLock<AnimatingImages>>,

    /// Whether or not we have animations that are running.
    has_running_animations: Cell<bool>,

    /// A map of nodes with in-progress CSS transitions or pending events.
    rooted_animation_nodes: DomRefCell<FxHashMap<NoTrace<OpaqueNode>, Dom<Node>>>,

    /// A map of nodes with in-progress image animations. This is kept outside
    /// of [`Self::animating_images`] as that data structure is shared with layout.
    rooted_image_nodes: DomRefCell<FxHashMap<NoTrace<OpaqueNode>, Dom<Node>>>,

    /// A list of pending animation-related events.
    pending_events: DomRefCell<Vec<TransitionOrAnimationEvent>>,

    /// The timeline value at the last time all animations were marked dirty.
    /// This is used to prevent marking animations dirty when the timeline
    /// has not changed.
    timeline_value_at_last_dirty: Cell<f64>,

    /// The animated nodes that are inside the viewport or within one
    /// viewport's distance of it, as of the last time their positions were
    /// looked at. Marking a node dirty costs a restyle, a layout and a paint,
    /// so the animations of the other nodes are not painted.
    nodes_in_view: DomRefCell<FxHashSet<NoTrace<OpaqueNode>>>,

    /// Animation ticks left before every animated node is marked dirty once
    /// and their positions are looked at again.
    ticks_until_positions_are_checked: Cell<u32>,

    /// Whether the positions are to be looked at right after the next reflow.
    check_positions_after_reflow: Cell<bool>,

    /// Whether a scrolling box was scrolled since the positions were looked at.
    viewport_scrolled: Cell<bool>,

    /// Which of the [`TICKS_BETWEEN_POSITION_CHECKS`] slices of the animated
    /// nodes is refreshed on this tick while there are animated nodes in sight.
    refresh_phase: Cell<u32>,

    /// The slice of the animated nodes whose positions are to be looked at
    /// again right after the next reflow, if any.
    slice_to_check_after_reflow: Cell<Option<u32>>,

    /// The animation timeline value of the last style query
    /// (`getComputedStyle()`) that marked a node out of sight dirty, and the
    /// nodes that it marked at that value. Reading several properties of the
    /// same style at the same animation time only needs to dirty each node once.
    timeline_value_at_last_query_refresh: Cell<f64>,
    queried_nodes_out_of_view: DomRefCell<FxHashSet<NoTrace<OpaqueNode>>>,

    /// The [`TimerId`] of the currently scheduled animated image update callback.
    #[no_trace]
    image_callback_timer_id: Cell<Option<TimerId>>,

    /// The script `Animation` objects (created by `Element.animate()` or
    /// `new Animation(effect)` with a `KeyframeEffect`) that target a node of
    /// this document, in creation order. They are tracked here so that
    /// `getAnimations()` can find them, so that the event loop keeps producing
    /// animation frames while one of them is running, and so that their
    /// keyframes are applied to the computed style of their target element.
    script_animations: DomRefCell<Vec<Dom<ScriptAnimation>>>,

    /// The inline style overrides applied for script animations, per target
    /// element, used to restore the element's own `style` attribute when no
    /// animation applies to it anymore.
    script_animation_styles:
        DomRefCell<FxHashMap<NoTrace<OpaqueNode>, ScriptAnimationStyleOverride>>,
}

/// The inline declarations injected into a target element's style attribute
/// for the script animations that target it.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct ScriptAnimationStyleOverride {
    /// The element whose style attribute this overrides.
    element: Dom<Element>,

    /// The author's inline style attribute declarations before the animation
    /// began applying.
    #[no_trace]
    #[ignore_malloc_size_of = "Stylo"]
    original_style_attribute: Option<ServoArc<Locked<PropertyDeclarationBlock>>>,

    /// The last declaration block this override wrote to the element.
    #[no_trace]
    #[ignore_malloc_size_of = "Stylo"]
    last_applied: Option<ServoArc<Locked<PropertyDeclarationBlock>>>,

    /// The properties the animations targeted in the last application, used
    /// to strip them from a style attribute changed by the page while
    /// animating.
    #[no_trace]
    #[ignore_malloc_size_of = "Stylo"]
    animated_ids: Vec<OwnedPropertyDeclarationId>,
}

/// How many animation ticks pass between two looks at the positions of the
/// animated nodes. A node that was left alone gets one frame every so often,
/// so that an animation which moves its node towards the viewport is seen in
/// time.
const TICKS_BETWEEN_POSITION_CHECKS: u32 = 12;

impl AnimationManager {
    pub(crate) fn new() -> Self {
        AnimationManager {
            sets: Default::default(),
            animating_images: Default::default(),
            has_running_animations: Cell::new(false),
            rooted_animation_nodes: Default::default(),
            rooted_image_nodes: Default::default(),
            pending_events: Default::default(),
            timeline_value_at_last_dirty: Cell::new(0.0),
            nodes_in_view: Default::default(),
            ticks_until_positions_are_checked: Default::default(),
            check_positions_after_reflow: Default::default(),
            viewport_scrolled: Default::default(),
            refresh_phase: Default::default(),
            slice_to_check_after_reflow: Default::default(),
            timeline_value_at_last_query_refresh: Default::default(),
            queried_nodes_out_of_view: Default::default(),
            image_callback_timer_id: Default::default(),
            script_animations: Default::default(),
            script_animation_styles: Default::default(),
        }
    }

    pub(crate) fn animating_images(&self) -> Arc<RwLock<AnimatingImages>> {
        self.animating_images.clone()
    }

    pub(crate) fn sets(&self) -> DocumentAnimationSet {
        self.sets.clone()
    }

    pub(crate) fn clear(&self) {
        self.sets.sets.write().clear();
        self.animating_images.write().node_to_state_map.clear();
        self.rooted_animation_nodes.borrow_mut().clear();
        self.rooted_image_nodes.borrow_mut().clear();
        self.nodes_in_view.borrow_mut().clear();
        self.queried_nodes_out_of_view.borrow_mut().clear();
        self.slice_to_check_after_reflow.set(None);
        self.pending_events.borrow_mut().clear();
        self.script_animations.borrow_mut().clear();
        self.script_animation_styles.borrow_mut().clear();
    }

    /// Adds a script `Animation` to the set of animations tracked for this
    /// document. Called by `Animation` when it starts playing, is sought, or
    /// one of its timing properties changes.
    pub(crate) fn register_script_animation(&self, animation: &ScriptAnimation) {
        let mut animations = self.script_animations.borrow_mut();
        if animations.iter().any(|existing| *existing == animation) {
            return;
        }
        animations.push(Dom::from_ref(animation));
    }

    /// The tracked script animations, rooted for the duration of the call.
    fn rooted_script_animations(&self) -> Vec<DomRoot<ScriptAnimation>> {
        self.script_animations
            .borrow()
            .iter()
            .map(|animation| DomRoot::from_ref(&**animation))
            .collect()
    }

    /// The script animations that are relevant for
    /// `document.getAnimations()`, in creation (composite) order.
    pub(crate) fn get_animations(&self) -> Vec<DomRoot<ScriptAnimation>> {
        self.rooted_script_animations()
            .into_iter()
            .filter(|animation| animation.is_relevant())
            .collect()
    }

    /// The script animations that are relevant for
    /// `element.getAnimations(options)`: those targeting `element` itself, or
    /// any of its inclusive descendants when `subtree` is set, in creation
    /// (composite) order.
    pub(crate) fn get_animations_for_element(
        &self,
        element: &Element,
        subtree: bool,
    ) -> Vec<DomRoot<ScriptAnimation>> {
        let element_node = element.upcast::<Node>();
        self.rooted_script_animations()
            .into_iter()
            .filter(|animation| animation.is_relevant())
            .filter(|animation| {
                let Some(target) = animation.effect_target_element() else {
                    return false;
                };
                let target_node = target.upcast::<Node>();
                if std::ptr::eq(target_node, element_node) {
                    return true;
                }
                if !subtree {
                    return false;
                }
                target_node
                    .inclusive_ancestors(ShadowIncluding::No)
                    .any(|ancestor| std::ptr::eq(&*ancestor, element_node))
            })
            .collect()
    }

    /// Updates the finished state of every tracked script animation. Called
    /// once per animation frame, when the document advances its timeline.
    fn update_script_animations(&self) {
        let animations = self.rooted_script_animations();
        if animations.is_empty() {
            return;
        }
        for animation in &animations {
            if animation.needs_animation_tick() {
                animation.update_after_frame_tick();
            }
        }
        // Stop tracking animations which are neither advancing nor relevant,
        // so that they can be collected. An animation which becomes relevant
        // again (play(), seeking, updateTiming(), ...) registers itself again.
        self.script_animations
            .borrow_mut()
            .retain(|animation| animation.needs_animation_tick() || animation.is_relevant());
    }

    /// The keyframe declarations that apply to each element with a script
    /// animation targeting it, at the animations' current times.
    fn desired_script_animation_declarations(
        &self,
    ) -> FxHashMap<NoTrace<OpaqueNode>, (DomRoot<Element>, PropertyDeclarationBlock)> {
        let mut desired: FxHashMap<
            NoTrace<OpaqueNode>,
            (DomRoot<Element>, PropertyDeclarationBlock),
        > = FxHashMap::default();
        for animation in self.rooted_script_animations() {
            let Some((element, block)) = animation.current_keyframe_declarations() else {
                continue;
            };
            let node = element.upcast::<Node>();
            if !node.is_connected() {
                continue;
            }
            let key = NoTrace(node.to_opaque());
            if let Some((_, merged)) = desired.get_mut(&key) {
                for declaration in block.declarations() {
                    merged.push(declaration.clone(), Importance::Normal);
                }
            } else {
                desired.insert(key, (element, block));
            }
        }
        desired
    }

    /// Applies the keyframes of the script animations to the `style` attribute
    /// of their target elements.
    ///
    /// This is the minimal way to make animated values visible to
    /// `getComputedStyle()` and to layout: the keyframe declared values are
    /// written as normal-importance inline declarations, merged with the
    /// author's own inline declarations, and the author's original style
    /// attribute is restored when no animation applies to the element anymore.
    ///
    /// FIXME: This does not go through the style system's animation cascade
    /// (`self.sets`, where CSS animations and transitions live), so the values
    /// are discrete (no interpolation) and `getAttribute("style")` does not
    /// show them while the animation runs.
    pub(crate) fn update_script_animation_styles(&self, no_gc: &NoGC) {
        if self.script_animations.borrow().is_empty() &&
            self.script_animation_styles.borrow().is_empty()
        {
            return;
        }
        let desired = self.desired_script_animation_declarations();
        let mut overrides = self.script_animation_styles.borrow_mut();

        // Restore elements which no longer have any script animation applying.
        let stale_nodes: Vec<NoTrace<OpaqueNode>> = overrides
            .keys()
            .filter(|key| !desired.contains_key(*key))
            .copied()
            .collect();
        for node in stale_nodes {
            let Some(state) = overrides.remove(&node) else {
                continue;
            };
            let element = &*state.element;
            let document = element.upcast::<Node>().owner_document();
            let lock = document.style_shared_author_lock();
            let current = element.style_attribute().borrow().clone();
            let restored = match (&state.last_applied, &current) {
                (Some(last), Some(current_block))
                    if !ServoArc::ptr_eq(current_block, last) =>
                {
                    // The page changed its inline style while the animation was
                    // applying: keep the page's declarations but drop the ones
                    // the animation injected.
                    let mut block = current_block.read_with(&lock.read()).clone();
                    remove_declarations(&mut block, &state.animated_ids);
                    Some(ServoArc::new(lock.wrap(block)))
                },
                // The page removed its style attribute while animating.
                (Some(_), None) => None,
                _ => state.original_style_attribute.clone(),
            };
            *element.style_attribute().safe_borrow_mut(no_gc) = restored;
            element.upcast::<Node>().dirty(no_gc, NodeDamage::Style);
        }

        for (node, (element, block)) in desired {
            let document = element.upcast::<Node>().owner_document();
            let lock = document.style_shared_author_lock();
            let current = element.style_attribute().borrow().clone();
            let animated_ids: Vec<OwnedPropertyDeclarationId> = block
                .declarations()
                .iter()
                .map(|declaration| declaration.id().to_owned())
                .collect();
            let state = overrides
                .entry(node)
                .or_insert_with(|| ScriptAnimationStyleOverride {
                    element: Dom::from_ref(&element),
                    original_style_attribute: current.clone(),
                    last_applied: None,
                    animated_ids: Vec::new(),
                });

            // If the page replaced its inline style attribute while we were
            // applying, use the current block (minus our declarations) as the
            // new base.
            let author_changed = match (&current, &state.last_applied) {
                (Some(current_block), Some(last_block)) => {
                    !ServoArc::ptr_eq(current_block, last_block)
                },
                (Some(current_block), None) => !state
                    .original_style_attribute
                    .as_ref()
                    .is_some_and(|original| ServoArc::ptr_eq(original, current_block)),
                (None, Some(_)) => true,
                (None, None) => false,
            };
            if author_changed {
                let mut base = match &current {
                    Some(current_block) => current_block.read_with(&lock.read()).clone(),
                    None => PropertyDeclarationBlock::new(),
                };
                remove_declarations(&mut base, &state.animated_ids);
                state.original_style_attribute = if base.declarations().is_empty() {
                    None
                } else {
                    Some(ServoArc::new(lock.wrap(base)))
                };
            }

            let mut merged = match &state.original_style_attribute {
                Some(original) => original.read_with(&lock.read()).clone(),
                None => PropertyDeclarationBlock::new(),
            };
            for declaration in block.declarations() {
                merged.push(declaration.clone(), Importance::Normal);
            }
            let unchanged = match &state.last_applied {
                Some(last) if !author_changed => *last.read_with(&lock.read()) == merged,
                _ => false,
            };
            if unchanged {
                continue;
            }
            let merged = ServoArc::new(lock.wrap(merged));
            *element.style_attribute().safe_borrow_mut(no_gc) = Some(merged.clone());
            state.last_applied = Some(merged);
            state.animated_ids = animated_ids;
            element.upcast::<Node>().dirty(no_gc, NodeDamage::Style);
        }
    }

    // Mark all animations dirty, if they haven't been marked dirty since the
    // specified `current_timeline_value`. Returns true if animations were marked
    // dirty or false otherwise.
    pub(crate) fn mark_animating_nodes_as_dirty(
        &self,
        no_gc: &NoGC,
        current_timeline_value: f64,
    ) -> bool {
        self.update_script_animation_styles(no_gc);
        if current_timeline_value <= self.timeline_value_at_last_dirty.get() {
            return false;
        }
        self.timeline_value_at_last_dirty
            .set(current_timeline_value);

        let sets = self.sets.sets.read();
        let rooted_nodes = self.rooted_animation_nodes.borrow();
        for node in sets
            .keys()
            .filter_map(|key| rooted_nodes.get(&NoTrace(key.node)))
        {
            node.dirty(no_gc, NodeDamage::Style);
        }

        true
    }

    /// Notes that a scrolling box of the document was scrolled.
    pub(crate) fn note_viewport_scrolled(&self) {
        self.viewport_scrolled.set(true);
    }

    /// A style query (`getComputedStyle()`) has to see the animation of `node`
    /// at the current time even when the node is out of sight and its animation
    /// is not being painted: mark its style dirty so the query's reflow
    /// computes it again.
    pub(crate) fn refresh_node_style_for_query(&self, cx: &mut JSContext, node: &Node) {
        // Script animations apply their keyframes as inline declarations and
        // resolve inherited/initial keyframe values from the computed style of
        // the element: flush pending style changes first so the element and its
        // parent have an up to date computed style. This is only needed for
        // nodes targeted by a script animation.
        let node_is_script_animated = self
            .script_animation_styles
            .borrow()
            .contains_key(&NoTrace(node.to_opaque())) ||
            self.rooted_script_animations().iter().any(|animation| {
                animation.effect_target_element().is_some_and(|target| {
                    std::ptr::eq(target.upcast::<Node>(), node)
                })
            });
        if node_is_script_animated {
            if let Some(element) = node.downcast::<Element>() {
                let _ = element.style(cx);
            }
        }
        // Script animations apply their keyframes as inline declarations: bring
        // them up to date (and dirty their target) before the query reads the
        // computed style.
        self.update_script_animation_styles(cx.no_gc());
        if !node.get_flag(NodeFlags::HAS_EVER_ANIMATED) {
            return;
        }
        let opaque = node.to_opaque();
        if self.nodes_in_view.borrow().contains(&NoTrace(opaque)) {
            return;
        }
        // `HAS_EVER_ANIMATED` stays set for the whole life of the node, but the
        // node may have no animation or transition left at all (a finished
        // transition, a removed animation). Dirtying it then would buy a
        // restyle, a layout and a paint of the whole document for nothing.
        if !self.node_has_animations(opaque) {
            return;
        }
        // Reading several properties of the same style at the same animation
        // time only needs the node dirtied once. Otherwise every property read
        // of a `getComputedStyle()` on an out-of-sight animated node would
        // restyle and lay out the document again.
        let timeline_value = node.owner_document().current_animation_timeline_value();
        if self.timeline_value_at_last_query_refresh.get() != timeline_value {
            self.timeline_value_at_last_query_refresh
                .set(timeline_value);
            self.queried_nodes_out_of_view.borrow_mut().clear();
        }
        if !self
            .queried_nodes_out_of_view
            .borrow_mut()
            .insert(NoTrace(opaque))
        {
            return;
        }
        node.dirty(cx.no_gc(), NodeDamage::Style);
    }

    /// Whether `opaque` has any animation or transition in [`Self::sets`]: one
    /// of its own, or one of its `::before` or `::after` pseudo-elements.
    fn node_has_animations(&self, opaque: OpaqueNode) -> bool {
        let sets = self.sets.sets.read();
        sets.contains_key(&AnimationSetKey::new_for_non_pseudo(opaque)) ||
            sets.contains_key(&AnimationSetKey::new_for_pseudo(
                opaque,
                PseudoElement::Before,
            )) ||
            sets.contains_key(&AnimationSetKey::new_for_pseudo(
                opaque,
                PseudoElement::After,
            ))
    }

    /// Notes that the viewport was resized: which animated nodes are in sight
    /// has to be worked out all over again, from a layout of the new size.
    pub(crate) fn note_viewport_resized(&self) {
        self.ticks_until_positions_are_checked.set(0);
        self.check_positions_after_reflow.set(true);
    }

    /// Like [`Self::mark_animating_nodes_as_dirty`], but marks dirty only the
    /// nodes that are in sight; see [`Self::nodes_in_view`].
    ///
    /// An animated node out of sight still gets one frame every
    /// [`TICKS_BETWEEN_POSITION_CHECKS`] ticks, so that an animation which moves
    /// its node towards the viewport is noticed. Those frames are handed out one
    /// slice of the nodes per tick instead of restyling and repainting every
    /// animated node of the document at once every so often: a page with an
    /// animation in sight is being laid out and painted anyway, so refreshing
    /// off-screen nodes in slices costs no extra frame, while a single refresh
    /// of every node would drop one frame every two hundred milliseconds (every
    /// hundred on a 120 Hz display). When nothing is in sight no frame is painted
    /// at all, so the refresh waits for every [`TICKS_BETWEEN_POSITION_CHECKS`]
    /// ticks instead.
    pub(crate) fn mark_animating_nodes_in_view_as_dirty(
        &self,
        cx: &mut JSContext,
        window: &Window,
        current_timeline_value: f64,
    ) -> bool {
        self.update_script_animation_styles(cx.no_gc());
        if current_timeline_value <= self.timeline_value_at_last_dirty.get() {
            return false;
        }
        self.timeline_value_at_last_dirty
            .set(current_timeline_value);

        let some_node_is_in_view = !self.nodes_in_view.borrow().is_empty();
        let phase = self.refresh_phase.get();
        self.refresh_phase
            .set((phase + 1) % TICKS_BETWEEN_POSITION_CHECKS);

        let mark_every_node;
        let refresh_slice;
        if some_node_is_in_view {
            // The page is being painted anyway: refresh the slice of this tick.
            // Every node is refreshed once every TICKS_BETWEEN_POSITION_CHECKS
            // ticks, but never all of them on the same tick.
            mark_every_node = false;
            refresh_slice = Some(phase);
            self.slice_to_check_after_reflow.set(Some(phase));
        } else if self.ticks_until_positions_are_checked.get() <= 1 {
            // Nothing is in sight: no frame is painted anyway. Refresh every
            // node at once every TICKS_BETWEEN_POSITION_CHECKS ticks, as the
            // first version did; the picture does not change on screen.
            self.ticks_until_positions_are_checked
                .set(TICKS_BETWEEN_POSITION_CHECKS);
            self.check_positions_after_reflow.set(true);
            self.slice_to_check_after_reflow.set(None);
            mark_every_node = true;
            refresh_slice = None;
        } else {
            self.ticks_until_positions_are_checked
                .set(self.ticks_until_positions_are_checked.get() - 1);
            mark_every_node = false;
            refresh_slice = None;
        }

        if !mark_every_node && self.viewport_scrolled.replace(false) {
            self.check_node_positions(window);
        }

        let sets = self.sets.sets.read();
        let rooted_nodes = self.rooted_animation_nodes.borrow();
        let nodes_in_view = self.nodes_in_view.borrow();
        for node in sets
            .keys()
            .filter_map(|key| rooted_nodes.get(&NoTrace(key.node)))
        {
            let opaque = node.to_opaque();
            if mark_every_node ||
                nodes_in_view.contains(&NoTrace(opaque)) ||
                refresh_slice.is_some_and(|slice| Self::slice_for_node(opaque) == slice)
            {
                node.dirty(cx.no_gc(), NodeDamage::Style);
            }
        }

        true
    }

    /// The slice of the periodic off-screen refresh that `node` belongs to.
    /// Mixing the address keeps nodes that were allocated one after the other
    /// from all falling into the same slice.
    fn slice_for_node(node: OpaqueNode) -> u32 {
        let mut hash = node.0 as u64;
        hash ^= hash >> 33;
        hash = hash.wrapping_mul(0xff51_afd7_ed55_8ccd);
        hash ^= hash >> 33;
        hash = hash.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        hash ^= hash >> 33;
        (hash % u64::from(TICKS_BETWEEN_POSITION_CHECKS)) as u32
    }

    /// The rectangle of the coordinate space of the initial containing block
    /// (which is the space that box area queries use) that is the viewport
    /// widened by one viewport on every side. `None` if the viewport has no
    /// size yet: nothing can be told about what is in sight then.
    fn near_viewport_rect(window: &Window) -> Option<Rect<f32, CSSPixel>> {
        let width = window.InnerWidth() as f32;
        let height = window.InnerHeight() as f32;
        if width <= 0.0 || height <= 0.0 {
            return None;
        }
        Some(Rect::new(
            Point2D::new(-width, -height),
            Size2D::new(3.0 * width, 3.0 * height),
        ))
    }

    /// Whether `element` is inside `band` (which is in the coordinate space of
    /// the initial containing block). A node with no box of its own, or whose
    /// box has no area (a wrapper whose `::before` or `::after` is what is seen,
    /// a `display: contents` element, a child of a replaced document), counts as
    /// being in sight: its animation cannot be placed, and leaving it unpainted
    /// would make what is on screen blink at the pace of the periodic refresh.
    fn node_is_in_view(window: &Window, element: &Node, band: &Rect<f32, CSSPixel>) -> bool {
        let Some(rect) = window.box_area_query_without_reflow(element, BoxAreaType::Border, false)
        else {
            return true;
        };
        let rect: Rect<f32, CSSPixel> = Rect::new(
            Point2D::new(rect.origin.x.to_f32_px(), rect.origin.y.to_f32_px()),
            Size2D::new(rect.size.width.to_f32_px(), rect.size.height.to_f32_px()),
        );
        // Compare inclusively: `Rect::intersects` uses strict inequalities, so
        // a box with zero width or height never intersects anything.
        rect.max_x() >= band.min_x() &&
            rect.min_x() <= band.max_x() &&
            rect.max_y() >= band.min_y() &&
            rect.min_y() <= band.max_y()
    }

    /// Works out which animated nodes are inside the viewport or within one
    /// viewport's distance of it, from the layout as it stands.
    fn check_node_positions(&self, window: &Window) {
        let band = Self::near_viewport_rect(window);
        let rooted_nodes = self.rooted_animation_nodes.borrow();
        let mut nodes_in_view = self.nodes_in_view.borrow_mut();
        nodes_in_view.clear();
        for (node, element) in rooted_nodes.iter() {
            let in_view = match band {
                Some(ref band) => Self::node_is_in_view(window, element, band),
                // No viewport size to speak of yet: keep painting every
                // animated node, as before the nodes out of sight were left
                // alone.
                None => true,
            };
            if in_view {
                nodes_in_view.insert(NoTrace(node.0));
            }
        }
    }

    /// Looks at the positions of the animated nodes of one `slice` (see
    /// [`Self::slice_for_node`]) and adds them to or removes them from
    /// [`Self::nodes_in_view`] after a reflow. The positions of the other
    /// animated nodes were looked at within the last
    /// [`TICKS_BETWEEN_POSITION_CHECKS`] ticks, or their nodes have not been in
    /// sight.
    fn check_node_positions_of_slice(&self, window: &Window, slice: u32) {
        let band = Self::near_viewport_rect(window);
        let rooted_nodes = self.rooted_animation_nodes.borrow();
        let mut nodes_in_view = self.nodes_in_view.borrow_mut();
        for (node, element) in rooted_nodes.iter() {
            if Self::slice_for_node(node.0) != slice {
                continue;
            }
            let in_view = match band {
                Some(ref band) => Self::node_is_in_view(window, element, band),
                None => true,
            };
            if in_view {
                nodes_in_view.insert(NoTrace(node.0));
            } else {
                nodes_in_view.remove(&NoTrace(node.0));
            }
        }
    }

    pub(crate) fn update_for_new_timeline_value(&self, window: &Window, now: f64) {
        let pipeline_id = window.pipeline_id();
        let mut sets = self.sets.sets.write();

        for (key, set) in sets.iter_mut() {
            self.start_pending_animations(key, set, now, pipeline_id);

            // When necessary, iterate our running animations to the next iteration.
            if now > self.timeline_value_at_last_dirty.get() {
                for animation in set.animations.iter_mut() {
                    if animation.iterate_if_necessary(now) {
                        self.add_animation_event(
                            key,
                            animation,
                            TransitionOrAnimationEventType::AnimationIteration,
                            now,
                            pipeline_id,
                        );
                    }
                }
            }

            self.finish_running_animations(key, set, now, pipeline_id);
        }

        self.unroot_unused_nodes(&sets);
        self.update_script_animations();
    }

    /// Cancel animations for the given node, if any exist.
    pub(crate) fn cancel_animations_for_node(&self, node: &Node) {
        if !node.get_flag(NodeFlags::HAS_EVER_ANIMATED) {
            return;
        }

        let opaque_node = node.to_opaque();
        let animation_keys = [
            AnimationSetKey::new_for_non_pseudo(opaque_node),
            AnimationSetKey::new_for_pseudo(opaque_node, PseudoElement::Before),
            AnimationSetKey::new_for_pseudo(opaque_node, PseudoElement::After),
        ];

        let mut animations = self.sets.sets.write();
        for key in animation_keys {
            if let Some(set) = animations.get_mut(&key) {
                set.cancel_all_animations();
            }
        }

        self.animating_images().write().remove(opaque_node);
        self.rooted_image_nodes
            .borrow_mut()
            .remove(&NoTrace(opaque_node));
    }

    /// This does five things:
    ///  - Cancel animations for any nodes that are no longer being rendered or delegating rendering.
    ///  - Process any new animations that were discovered after reflow.
    ///  - Collect pending events for any animations that changed state.
    ///  - Root any nodes with newly animating images
    ///  - Schedule an image update for newly animating images
    pub(crate) fn do_post_reflow_update(&self, window: &Window, now: f64) {
        let mut sets = self.sets.sets.write();
        {
            let rooted_nodes = self.rooted_animation_nodes.borrow();
            for (key, set) in sets.iter_mut() {
                if rooted_nodes.get(&NoTrace(key.node)).is_some_and(|node| {
                    !node.is_being_rendered_or_delegates_rendering(key.pseudo_element)
                }) {
                    set.cancel_all_animations();
                }
            }
        }

        let pipeline_id = window.pipeline_id();
        self.root_newly_animating_dom_nodes(window, &sets);

        for (key, set) in sets.iter_mut() {
            self.handle_canceled_animations(key, set, now, pipeline_id);
            self.handle_new_animations(key, set, now, pipeline_id);
        }

        // Remove empty states from our collection of states in order to free
        // up space as soon as we are no longer tracking any animations for
        // a node.
        sets.retain(|_, state| !state.is_empty());
        let have_running_animations = sets.values().any(|state| state.needs_animation_ticks()) ||
            self.script_animations
                .borrow()
                .iter()
                .any(|animation| animation.needs_animation_tick());

        self.update_running_animations_presence(window, have_running_animations);

        // Cancel animations for any images that are no longer rendering.
        self.rooted_image_nodes
            .borrow_mut()
            .retain(|opaque_node, node| {
                if node.is_being_rendered(None) {
                    return true;
                }
                self.animating_images.write().remove(opaque_node.0);
                false
            });

        if self.animating_images().write().clear_dirty() {
            self.root_nodes_with_newly_animating_images();
            self.maybe_schedule_image_animation_update(window, now);
        }

        if self.check_positions_after_reflow.take() {
            self.check_node_positions(window);
        }
        if let Some(slice) = self.slice_to_check_after_reflow.take() {
            self.check_node_positions_of_slice(window, slice);
        }
    }

    pub(crate) fn update_active_image_animation_frames(&self, window: &Window, now: f64) {
        if self.animating_images.read().is_empty() {
            return;
        }

        let updates = self
            .animating_images
            .write()
            .node_to_state_map
            .values_mut()
            .filter_map(|state| {
                if !state.update_frame_for_animation_timeline_value(now) {
                    return None;
                }

                let image = &state.image;
                let frame = image
                    .frame_data(state.active_frame)
                    .expect("No frame found")
                    .clone();
                if let Some(mut descriptor) =
                    image.webrender_image_descriptor_and_offset_for_frame()
                {
                    descriptor.offset = frame.byte_range.start as i32;
                    Some(ImageUpdate::UpdateImageForAnimation(
                        image.id.unwrap(),
                        descriptor,
                    ))
                } else {
                    error!("Doing normal image update which will be slow!");
                    None
                }
            })
            .collect();
        window
            .paint_api()
            .update_images(window.webview_id().into(), updates);

        self.maybe_schedule_image_animation_update(window, now);
    }

    fn root_nodes_with_newly_animating_images(&self) {
        let mut rooted_nodes = self.rooted_image_nodes.borrow_mut();
        for opaque_node in self.animating_images.read().node_to_state_map.keys() {
            root_node_and_mark_as_having_animated(&mut rooted_nodes, *opaque_node);
        }
    }

    fn maybe_schedule_image_animation_update(&self, window: &Window, now: f64) {
        with_script_thread(|script_thread| {
            if let Some(current_timer_id) = self.image_callback_timer_id.take() {
                self.image_callback_timer_id.set(None);
                script_thread.cancel_timer(current_timer_id);
            }

            if let Some(duration) = self.duration_to_next_image_animation_frame(now) {
                let trusted_window = Trusted::new(window);
                let timer_id = script_thread.schedule_timer(timers::TimerEventRequest {
                    callback: Box::new(move || {
                        let window = trusted_window.root();
                        window.Document().set_has_pending_animated_image_update();
                    }),
                    duration,
                });
                self.image_callback_timer_id.set(Some(timer_id));
            }
        })
    }

    fn duration_to_next_image_animation_frame(&self, now: f64) -> Option<Duration> {
        self.animating_images
            .read()
            .node_to_state_map
            .values()
            .filter_map(|state| state.duration_to_next_frame(now))
            .min()
    }

    fn update_running_animations_presence(&self, window: &Window, new_value: bool) {
        let had_running_animations = self.has_running_animations.get();
        if new_value == had_running_animations {
            return;
        }

        self.has_running_animations.set(new_value);
        self.handle_animation_presence_or_pending_events_change(window);
    }

    fn handle_animation_presence_or_pending_events_change(&self, window: &Window) {
        let has_running_animations = self.has_running_animations.get();
        let has_pending_events = !self.pending_events.borrow().is_empty();

        // Do not send the AnimationCallbacksAbsent state until all pending
        // animation events are delivered.
        let state = match has_running_animations || has_pending_events {
            true => AnimationsPresentState::AnimationsPresent,
            false => AnimationsPresentState::NoAnimationsPresent,
        };
        window.send_to_constellation(ScriptToConstellationMessage::ChangeRunningAnimationsState(
            state,
        ));
    }

    pub(crate) fn running_animation_count(&self) -> usize {
        let script_animations = self
            .script_animations
            .borrow()
            .iter()
            .filter(|animation| animation.needs_animation_tick())
            .count();
        self.sets
            .sets
            .read()
            .values()
            .map(|state| state.running_animation_and_transition_count())
            .sum::<usize>() +
            script_animations
    }

    /// Walk through the list of pending animations and start all of the ones that
    /// have left the delay phase.
    fn start_pending_animations(
        &self,
        key: &AnimationSetKey,
        set: &mut ElementAnimationSet,
        now: f64,
        pipeline_id: PipelineId,
    ) {
        for animation in set.animations.iter_mut() {
            if animation.state == AnimationState::Pending && animation.started_at <= now {
                animation.state = AnimationState::Running;
                self.add_animation_event(
                    key,
                    animation,
                    TransitionOrAnimationEventType::AnimationStart,
                    now,
                    pipeline_id,
                );
            }
        }

        for transition in set.transitions.iter_mut() {
            if transition.state == AnimationState::Pending && transition.start_time <= now {
                transition.state = AnimationState::Running;
                self.add_transition_event(
                    key,
                    transition,
                    TransitionOrAnimationEventType::TransitionStart,
                    now,
                    pipeline_id,
                );
            }
        }
    }

    /// Walk through the list of running animations and remove all of the ones that
    /// have ended.
    fn finish_running_animations(
        &self,
        key: &AnimationSetKey,
        set: &mut ElementAnimationSet,
        now: f64,
        pipeline_id: PipelineId,
    ) {
        for animation in set.animations.iter_mut() {
            if animation.state == AnimationState::Running && animation.has_ended(now) {
                animation.state = AnimationState::Finished;
                self.add_animation_event(
                    key,
                    animation,
                    TransitionOrAnimationEventType::AnimationEnd,
                    now,
                    pipeline_id,
                );
            }
        }

        for transition in set.transitions.iter_mut() {
            if transition.state == AnimationState::Running && transition.has_ended(now) {
                transition.state = AnimationState::Finished;
                self.add_transition_event(
                    key,
                    transition,
                    TransitionOrAnimationEventType::TransitionEnd,
                    now,
                    pipeline_id,
                );
            }
        }
    }

    /// Send events for canceled animations. Currently this only handles canceled
    /// transitions, but eventually this should handle canceled CSS animations as
    /// well.
    fn handle_canceled_animations(
        &self,
        key: &AnimationSetKey,
        set: &mut ElementAnimationSet,
        now: f64,
        pipeline_id: PipelineId,
    ) {
        for transition in &set.transitions {
            if transition.state == AnimationState::Canceled {
                self.add_transition_event(
                    key,
                    transition,
                    TransitionOrAnimationEventType::TransitionCancel,
                    now,
                    pipeline_id,
                );
            }
        }

        for animation in &set.animations {
            if animation.state == AnimationState::Canceled {
                self.add_animation_event(
                    key,
                    animation,
                    TransitionOrAnimationEventType::AnimationCancel,
                    now,
                    pipeline_id,
                );
            }
        }

        set.clear_canceled_animations();
    }

    fn handle_new_animations(
        &self,
        key: &AnimationSetKey,
        set: &mut ElementAnimationSet,
        now: f64,
        pipeline_id: PipelineId,
    ) {
        for animation in set.animations.iter_mut() {
            animation.is_new = false;
        }

        for transition in set.transitions.iter_mut() {
            if transition.is_new {
                self.add_transition_event(
                    key,
                    transition,
                    TransitionOrAnimationEventType::TransitionRun,
                    now,
                    pipeline_id,
                );
                transition.is_new = false;
            }
        }
    }

    /// Ensure that all nodes with new animations are rooted. This should be called
    /// immediately after a restyle, to ensure that these addresses are still valid.
    fn root_newly_animating_dom_nodes(
        &self,
        window: &Window,
        sets: &style::FxHashMap<AnimationSetKey, ElementAnimationSet>,
    ) {
        let band = Self::near_viewport_rect(window);
        let mut rooted_nodes = self.rooted_animation_nodes.borrow_mut();
        for (key, set) in sets.iter() {
            let opaque_node = key.node;
            if rooted_nodes.contains_key(&NoTrace(opaque_node)) {
                continue;
            }

            if set.animations.iter().any(|animation| animation.is_new) ||
                set.transitions.iter().any(|transition| transition.is_new)
            {
                root_node_and_mark_as_having_animated(&mut rooted_nodes, opaque_node);
                // Its animation starts now, so it is painted from the first
                // frame on when it is anywhere near the viewport; one that
                // starts out of sight is picked up by its refresh slice, the
                // same as any other node out of sight.
                let Some(node) = rooted_nodes.get(&NoTrace(opaque_node)) else {
                    continue;
                };
                let in_view = match band {
                    Some(ref band) => Self::node_is_in_view(window, node, band),
                    None => true,
                };
                if in_view {
                    self.nodes_in_view.borrow_mut().insert(NoTrace(opaque_node));
                }
            }
        }
    }

    // Unroot any nodes that we have rooted but are no longer tracking animations for.
    fn unroot_unused_nodes(&self, sets: &style::FxHashMap<AnimationSetKey, ElementAnimationSet>) {
        let pending_events = self.pending_events.borrow();
        let nodes: style::FxHashSet<OpaqueNode> = sets.keys().map(|key| key.node).collect();
        let pending_nodes: style::FxHashSet<OpaqueNode> =
            pending_events.iter().map(|event| event.node).collect();
        self.rooted_animation_nodes
            .borrow_mut()
            .retain(|node, _| nodes.contains(&node.0) || pending_nodes.contains(&node.0));
        self.nodes_in_view
            .borrow_mut()
            .retain(|node| nodes.contains(&node.0) || pending_nodes.contains(&node.0));
    }

    fn add_transition_event(
        &self,
        key: &AnimationSetKey,
        transition: &Transition,
        event_type: TransitionOrAnimationEventType,
        now: f64,
        pipeline_id: PipelineId,
    ) {
        // Calculate the `elapsed-time` property of the event and take the absolute
        // value to prevent -0 values.
        let elapsed_time = match event_type {
            TransitionOrAnimationEventType::TransitionRun |
            TransitionOrAnimationEventType::TransitionStart => transition
                .property_animation
                .duration
                .min((-transition.delay).max(0.)),
            TransitionOrAnimationEventType::TransitionEnd => transition.property_animation.duration,
            TransitionOrAnimationEventType::TransitionCancel => {
                (now - transition.start_time).max(0.)
            },
            _ => unreachable!(),
        }
        .abs();

        self.pending_events
            .borrow_mut()
            .push(TransitionOrAnimationEvent {
                pipeline_id,
                event_type,
                node: key.node,
                pseudo_element: key.pseudo_element,
                property_or_animation_name: transition
                    .property_animation
                    .property_id()
                    .name()
                    .into(),
                elapsed_time,
            });
    }

    fn add_animation_event(
        &self,
        key: &AnimationSetKey,
        animation: &Animation,
        event_type: TransitionOrAnimationEventType,
        now: f64,
        pipeline_id: PipelineId,
    ) {
        let iteration_index = match animation.iteration_state {
            KeyframesIterationState::Finite(current, _) |
            KeyframesIterationState::Infinite(current) => current,
        };

        let active_duration = match animation.iteration_state {
            KeyframesIterationState::Finite(_, max) => max * animation.duration,
            KeyframesIterationState::Infinite(_) => f64::MAX,
        };

        // Calculate the `elapsed-time` property of the event and take the absolute
        // value to prevent -0 values.
        let elapsed_time = match event_type {
            TransitionOrAnimationEventType::AnimationStart => {
                (-animation.delay).max(0.).min(active_duration)
            },
            TransitionOrAnimationEventType::AnimationIteration => {
                iteration_index * animation.duration
            },
            TransitionOrAnimationEventType::AnimationEnd => {
                (iteration_index * animation.duration) + animation.current_iteration_duration()
            },
            TransitionOrAnimationEventType::AnimationCancel => {
                (iteration_index * animation.duration) + (now - animation.started_at).max(0.)
            },
            _ => unreachable!(),
        }
        .abs();

        self.pending_events
            .borrow_mut()
            .push(TransitionOrAnimationEvent {
                pipeline_id,
                event_type,
                node: key.node,
                pseudo_element: key.pseudo_element,
                property_or_animation_name: animation.name.clone(),
                elapsed_time,
            });
    }

    /// An implementation of the final steps of
    /// <https://drafts.csswg.org/web-animations-1/#update-animations-and-send-events>.
    pub(crate) fn send_pending_events(&self, window: &Window, cx: &mut js::context::JSContext) {
        // > 4. Let events to dispatch be a copy of doc’s pending animation event queue.
        // > 5. Clear doc’s pending animation event queue.
        //
        // Take all of the events here, in case sending one of these events
        // triggers adding new events by forcing a layout.
        let events = std::mem::take(&mut *self.pending_events.safe_borrow_mut(cx.no_gc()));
        if events.is_empty() {
            return;
        }

        // > 6. Perform a stable sort of the animation events in events to dispatch as follows:
        // >    1. Sort the events by their scheduled event time such that events that were
        // >       scheduled to occur earlier sort before events scheduled to occur later, and
        // >       events whose scheduled event time is unresolved sort before events with a
        // >       resolved scheduled event time.
        // >    2. Within events with equal scheduled event times, sort by their composite
        // >       order.
        //
        // TODO: Sorting of animation events isn't done yet.

        // 7. Dispatch each of the events in events to dispatch at their corresponding
        // target using the order established in the previous step.
        for event in events.into_iter() {
            // We root the node here to ensure that sending this event doesn't
            // unroot it as a side-effect.
            let node = match self
                .rooted_animation_nodes
                .borrow()
                .get(&NoTrace(event.node))
            {
                Some(node) => DomRoot::from_ref(&**node),
                None => {
                    warn!("Tried to send an event for an unrooted node");
                    continue;
                },
            };

            let event_atom = match event.event_type {
                TransitionOrAnimationEventType::AnimationEnd => atom!("animationend"),
                TransitionOrAnimationEventType::AnimationStart => atom!("animationstart"),
                TransitionOrAnimationEventType::AnimationCancel => atom!("animationcancel"),
                TransitionOrAnimationEventType::AnimationIteration => atom!("animationiteration"),
                TransitionOrAnimationEventType::TransitionCancel => atom!("transitioncancel"),
                TransitionOrAnimationEventType::TransitionEnd => atom!("transitionend"),
                TransitionOrAnimationEventType::TransitionRun => atom!("transitionrun"),
                TransitionOrAnimationEventType::TransitionStart => atom!("transitionstart"),
            };
            let parent = EventInit {
                bubbles: true,
                cancelable: false,
                composed: false,
            };

            let property_or_animation_name =
                TracedDOMString::from(event.property_or_animation_name).root();
            let pseudo_element = event
                .pseudo_element
                .map_or_else(DOMString::new, |pseudo_element| {
                    DOMString::from(pseudo_element.to_css_string())
                });
            let elapsed_time = Finite::new(event.elapsed_time as f32).unwrap();
            let window = node.owner_window();

            if event.event_type.is_transition_event() {
                let event_init = TransitionEventInit {
                    parent,
                    propertyName: property_or_animation_name,
                    elapsedTime: elapsed_time,
                    pseudoElement: pseudo_element,
                };
                TransitionEvent::new(cx, &window, event_atom, &event_init)
                    .upcast::<Event>()
                    .fire(cx, node.upcast());
            } else {
                let event_init = AnimationEventInit {
                    parent,
                    animationName: property_or_animation_name,
                    elapsedTime: elapsed_time,
                    pseudoElement: pseudo_element,
                };
                AnimationEvent::new(cx, &window, event_atom, &event_init)
                    .upcast::<Event>()
                    .fire(cx, node.upcast());
            }
        }

        if self.pending_events.borrow().is_empty() {
            self.handle_animation_presence_or_pending_events_change(window);
        }
    }
}

/// The type of transition event to trigger. These are defined by
/// CSS Transitions § 6.1 and CSS Animations § 4.2
#[derive(Clone, Debug, Deserialize, JSTraceable, MallocSizeOf, Serialize)]
pub(crate) enum TransitionOrAnimationEventType {
    /// "The transitionrun event occurs when a transition is created (i.e., when it
    /// is added to the set of running transitions)."
    TransitionRun,
    /// "The transitionstart event occurs when a transition’s delay phase ends."
    TransitionStart,
    /// "The transitionend event occurs at the completion of the transition. In the
    /// case where a transition is removed before completion, such as if the
    /// transition-property is removed, then the event will not fire."
    TransitionEnd,
    /// "The transitioncancel event occurs when a transition is canceled."
    TransitionCancel,
    /// "The animationstart event occurs at the start of the animation. If there is
    /// an animation-delay then this event will fire once the delay period has expired."
    AnimationStart,
    /// "The animationiteration event occurs at the end of each iteration of an
    /// animation, except when an animationend event would fire at the same time."
    AnimationIteration,
    /// "The animationend event occurs when the animation finishes"
    AnimationEnd,
    /// "The animationcancel event occurs when the animation stops running in a way
    /// that does not fire an animationend event..."
    AnimationCancel,
}

impl TransitionOrAnimationEventType {
    /// Whether or not this event is a transition-related event.
    pub(crate) fn is_transition_event(&self) -> bool {
        match *self {
            Self::TransitionRun |
            Self::TransitionEnd |
            Self::TransitionCancel |
            Self::TransitionStart => true,
            Self::AnimationEnd |
            Self::AnimationIteration |
            Self::AnimationStart |
            Self::AnimationCancel => false,
        }
    }
}

#[derive(Deserialize, JSTraceable, MallocSizeOf, Serialize)]
/// A transition or animation event.
pub(crate) struct TransitionOrAnimationEvent {
    /// The pipeline id of the layout task that sent this message.
    #[no_trace]
    pub(crate) pipeline_id: PipelineId,
    /// The type of transition event this should trigger.
    pub(crate) event_type: TransitionOrAnimationEventType,
    /// The address of the node which owns this transition.
    #[no_trace]
    pub(crate) node: OpaqueNode,
    /// The pseudo element for this transition or animation, if applicable.
    #[no_trace]
    pub(crate) pseudo_element: Option<PseudoElement>,
    /// The name of the property that is transitioning (in the case of a transition)
    /// or the name of the animation (in the case of an animation).
    #[no_trace]
    pub(crate) property_or_animation_name: Atom,
    /// The elapsed time property to send with this transition event.
    pub(crate) elapsed_time: f64,
}

/// The `PropertyId` of a declaration identifier.
fn property_id_of(id: &OwnedPropertyDeclarationId) -> PropertyId {
    match id {
        OwnedPropertyDeclarationId::Longhand(longhand) => PropertyId::NonCustom((*longhand).into()),
        OwnedPropertyDeclarationId::Custom(name) => PropertyId::Custom(name.clone()),
    }
}

/// Removes every declaration of the given properties from `block`.
fn remove_declarations(block: &mut PropertyDeclarationBlock, ids: &[OwnedPropertyDeclarationId]) {
    for id in ids {
        let property_id = property_id_of(id);
        while let Some(index) = block.first_declaration_to_remove(&property_id) {
            block.remove_property(&property_id, index);
        }
    }
}

/// Inserts [opaque_node] into [rooted_nodes], if it isn't already present. This should be
/// called immediately after a restyle, to ensure that these addresses are still valid.
fn root_node_and_mark_as_having_animated(
    rooted_nodes: &mut FxHashMap<NoTrace<OpaqueNode>, Dom<Node>>,
    opaque_node: OpaqueNode,
) {
    #[expect(unsafe_code)]
    rooted_nodes.entry(NoTrace(opaque_node)).or_insert_with(|| {
        // SAFETY: This should be safe as this method is run directly after layout,
        // which should not remove any nodes.
        let address = UntrustedNodeAddress(opaque_node.0 as *const c_void);
        let node = unsafe { DomRoot::from_ref(&*from_untrusted_node_address(address)) };
        node.set_flag(NodeFlags::HAS_EVER_ANIMATED, true);
        node.as_traced()
    });
}
