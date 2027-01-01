/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::VecDeque;

use euclid::Scale;
use paint_api::display_list::{PaintTimingInfo, ScrollTree, ScrollType, SpatialTreeNodeInfo};
use paint_api::{CompositionPipeline, PipelineExitSource};
use rustc_hash::FxHashMap;
use servo_base::Epoch;
use servo_base::id::{ContainerTimingID, LCPCandidateID, PipelineId, ScrollTreeNodeId};
use style_traits::CSSPixel;
use webrender_api::ExternalScrollId;
use webrender_api::units::{DevicePixel, LayoutRect, LayoutSize, LayoutVector2D};
use webrender_api::{Epoch as WebRenderEpoch, PipelineId as WebRenderPipelineId};

use crate::painter::PaintMetricState;
use crate::web_content_animation::PipelineAnimations;

/// The display list in `Paint` was culled to the viewport expanded by this many
/// viewport sizes in every direction (see `DISPLAY_PORT_MARGIN_VIEWPORTS` and
/// `DisplayPortState` in `components/layout/display_list/mod.rs`). `Paint` cannot
/// depend on the layout crate, so both values must be kept in sync. A display
/// list has display items for scroll offsets within this margin of the offsets
/// it was built with; scrolling farther reveals content that was culled out of
/// it (blank background until a new display list built with newer offsets
/// arrives).
pub(crate) const DISPLAY_PORT_MARGIN_VIEWPORTS: f32 = 1.0;

/// A scroll delta that could not be applied because it would have moved a scroll
/// node outside the display port of the current display list. Kept by
/// `WebViewRenderer` and applied once a display list built with newer offsets
/// arrives, so fast scrolling never shows content culled out of the display list.
#[derive(Clone, Copy)]
pub(crate) struct DeferredScroll {
    pub external_scroll_id: ExternalScrollId,
    /// The unapplied delta in page (CSS) pixels.
    pub delta: LayoutVector2D,
    pub scroll_type: ScrollType,
}

pub(crate) struct PipelineDetails {
    /// The pipeline associated with this PipelineDetails object.
    pub pipeline: Option<CompositionPipeline>,

    /// The id of the parent pipeline, if any.
    pub parent_pipeline_id: Option<PipelineId>,

    /// The ids of the child pipelines for this pipeline.
    pub children: Vec<PipelineId>,

    /// A map of `<iframe>` [`PipelineId`]s to their rectangle and containing [`ScrollTreeNodeId`].
    /// This can be used to translate from coordinates within an `<iframe>` to root WebView
    /// coordinates.
    pub iframes: FxHashMap<WebRenderPipelineId, (ScrollTreeNodeId, LayoutRect)>,

    /// Whether animations are running
    pub animations_running: bool,

    /// Whether there are animation callbacks
    pub animation_callbacks_running: bool,

    /// Whether to use less resources by stopping animations.
    pub throttled: bool,

    /// The `Paint`-side [ScrollTree]. This is used to allow finding and scrolling
    /// nodes in `Paint` before forwarding new offsets to WebRender.
    pub scroll_tree: ScrollTree,

    /// The scroll offsets that the current display list was built (and whose
    /// display port was culled) with, captured when that display list is
    /// installed. `scroll_tree` holds Paint's possibly newer offsets, which are
    /// the ones WebRender renders the display list at. Scroll offsets are kept
    /// within these build offsets plus or minus `display_port_margin` so that
    /// the rendered offsets always have display items (see
    /// `clamp_offset_to_display_port`).
    pub display_list_build_scroll_offsets: FxHashMap<ExternalScrollId, LayoutVector2D>,

    /// The per-axis display port margin of the current display list (its viewport
    /// size times [`DISPLAY_PORT_MARGIN_VIEWPORTS`]).
    pub display_port_margin: LayoutSize,

    /// The paint metric status of the first paint.
    pub first_paint_metric: PaintMetricState,

    /// The paint metric status of the first contentful paint.
    pub first_contentful_paint_metric: PaintMetricState,

    /// LCP candidates waiting to be presented, in order by [WebRenderEpoch]
    pub lcp_candidates: VecDeque<(WebRenderEpoch, (LCPCandidateID, usize), PaintTimingInfo)>,

    /// Container Timing updates waiting to be presented, in order by [WebRenderEpoch].
    pub container_timing_candidates: VecDeque<(WebRenderEpoch, Vec<ContainerTimingID>)>,

    /// The CSS pixel to device pixel scale of the viewport of this pipeline, including
    /// page zoom, but not including any pinch zoom amount. This is used to detect
    /// situations where the current display list is for an old scale.
    pub viewport_scale: Option<Scale<f32, CSSPixel, DevicePixel>>,

    /// Which parts of Servo have reported that this `Pipeline` has exited. Only when all
    /// have done so will it be discarded.
    pub exited: PipelineExitSource,

    /// The [`Epoch`] of the latest display list received for this `Pipeline` or `None` if no
    /// display list has been received.
    pub display_list_epoch: Option<Epoch>,

    /// Paint-driven animations associated with this [`PipelineDetails`]. Currently only text caret
    /// is handled this way.
    ///
    /// Note: This does not manage animations and transitions from CSS or for user input
    /// interaction.
    pub animations: PipelineAnimations,
}

impl PipelineDetails {
    pub(crate) fn animation_callbacks_running(&self) -> bool {
        self.animation_callbacks_running
    }

    pub(crate) fn animating(&self) -> bool {
        !self.throttled && (self.animation_callbacks_running || self.animations_running)
    }
}

impl PipelineDetails {
    pub(crate) fn new() -> PipelineDetails {
        PipelineDetails {
            pipeline: None,
            parent_pipeline_id: None,
            children: Default::default(),
            iframes: Default::default(),
            viewport_scale: None,
            animations_running: false,
            animation_callbacks_running: false,
            throttled: false,
            scroll_tree: ScrollTree::default(),
            display_list_build_scroll_offsets: Default::default(),
            display_port_margin: LayoutSize::zero(),
            first_paint_metric: PaintMetricState::Waiting,
            first_contentful_paint_metric: PaintMetricState::Waiting,
            lcp_candidates: VecDeque::new(),
            container_timing_candidates: VecDeque::new(),
            exited: PipelineExitSource::empty(),
            display_list_epoch: None,
            animations: Default::default(),
        }
    }

    pub(crate) fn install_new_scroll_tree_and_iframes(
        &mut self,
        new_scroll_tree: ScrollTree,
        iframes: FxHashMap<WebRenderPipelineId, (ScrollTreeNodeId, LayoutRect)>,
        viewport_size: LayoutSize,
    ) {
        // Capture the offsets layout built this display list (and culled its display
        // port) with, before restoring Paint's possibly newer offsets below.
        self.display_list_build_scroll_offsets = new_scroll_tree.scroll_offsets();
        self.display_port_margin = LayoutSize::new(
            viewport_size.width * DISPLAY_PORT_MARGIN_VIEWPORTS,
            viewport_size.height * DISPLAY_PORT_MARGIN_VIEWPORTS,
        );
        let old_scroll_offsets = self.scroll_tree.scroll_offsets();
        self.scroll_tree = new_scroll_tree;
        self.scroll_tree.set_all_scroll_offsets(&old_scroll_offsets);
        self.iframes = iframes;
    }

    /// Clamp a scroll offset to the range covered by the display list's display
    /// port: the offsets the list was built with, plus or minus the display port
    /// margin on each axis. Content for offsets outside of this range was culled
    /// out of the display list (see `DisplayPortState` in `layout::display_list`),
    /// so rendering the list there would show blank background. Returns `offset`
    /// unchanged when no build offset is known for the node.
    pub(crate) fn clamp_offset_to_display_port(
        &self,
        external_scroll_id: ExternalScrollId,
        offset: LayoutVector2D,
    ) -> LayoutVector2D {
        let Some(built_offset) = self
            .display_list_build_scroll_offsets
            .get(&external_scroll_id)
        else {
            return offset;
        };
        if self.display_port_margin.width <= 0.0 || self.display_port_margin.height <= 0.0 {
            return offset;
        }
        LayoutVector2D::new(
            offset.x.clamp(
                built_offset.x - self.display_port_margin.width,
                built_offset.x + self.display_port_margin.width,
            ),
            offset.y.clamp(
                built_offset.y - self.display_port_margin.height,
                built_offset.y + self.display_port_margin.height,
            ),
        )
    }

    /// Clamp every scroll node of Paint's scroll tree to the display port of the
    /// display list that was just installed (see `clamp_offset_to_display_port`).
    /// Returns `(external_scroll_id, Option<DeferredScroll>)` for every node whose
    /// offset was clamped; the deferred scroll holds the unapplied remainder, if
    /// any, which can be applied once a display list built with newer offsets
    /// arrives.
    pub(crate) fn clamp_scroll_offsets_to_display_port(
        &mut self,
    ) -> Vec<(ExternalScrollId, Option<DeferredScroll>)> {
        let mut result = Vec::new();
        let external_scroll_ids: Vec<_> = self
            .scroll_tree
            .nodes
            .iter()
            .filter_map(|node| match &node.info {
                SpatialTreeNodeInfo::Scroll(info) => Some(info.external_id),
                _ => None,
            })
            .collect();
        for external_scroll_id in external_scroll_ids {
            let Some(current_offset) = self.scroll_tree.scroll_offset(external_scroll_id) else {
                continue;
            };
            let clamped_offset =
                self.clamp_offset_to_display_port(external_scroll_id, current_offset);
            if clamped_offset == current_offset {
                continue;
            }
            let applied_offset = self
                .scroll_tree
                .set_scroll_offset_for_node_with_external_scroll_id(
                    external_scroll_id,
                    clamped_offset,
                    ScrollType::InputEvents,
                )
                .unwrap_or(current_offset);
            if applied_offset == current_offset {
                continue;
            }
            let leftover = current_offset - applied_offset;
            result.push((
                external_scroll_id,
                (leftover != LayoutVector2D::zero()).then_some(DeferredScroll {
                    external_scroll_id,
                    delta: leftover,
                    scroll_type: ScrollType::InputEvents,
                }),
            ));
        }
        result
    }
}
