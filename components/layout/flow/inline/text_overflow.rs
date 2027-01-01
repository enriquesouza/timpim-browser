/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Truncation of overflowing lines for `text-overflow` and `line-clamp`.
//!
//! Both features replace the end of the visible content of a line box with an
//! ellipsis character (U+2026):
//!
//!  - `text-overflow: ellipsis` truncates every line that overflows the content box
//!    of the block container in the inline axis. As in Chromium, the property only
//!    applies when the inline-axis overflow of the box is not `visible`; the initial
//!    `clip` value does not change any behavior.
//!
//!  - `line-clamp: <n>` (the longhand that the legacy `-webkit-line-clamp` shorthand
//!    sets in other engines) limits the block to its first `n` line boxes, painting
//!    an ellipsis at the end of the `n`th line when more content would follow and
//!    discarding the rest of the inline content.
//!
//! The truncation happens while the line is still a list of [`LineItem`]s, right
//! before `LineItemLayout` converts it into fragments. That way the line alignment
//! (which runs after truncation) and the fragments themselves reflect the truncated
//! content, and the ellipsis is painted by the normal text painting path as an
//! ordinary [`TextFragment`].

use std::ops::Range;
use std::sync::Arc;

use app_units::Au;
use fonts::{FontRef, ShapedText, ShapedTextSlice, ShapedTextSlicer, TrailingWhiteSpace};
use itertools::Either;
use layout_api::AxesOverflow;
use servo_base::text::Utf32CodeUnits;
use style::Zero;
use style::properties::ComputedValues;
use style::values::computed::Overflow;
use style::values::generics::box_::BlockEllipsis;
use style::values::specified::text::TextOverflowSide;
use unicode_bidi::Level;

use super::inline_box::InlineBoxIdentifier;
use super::line::{LineItem, TextRunLineItem};
use super::text_run::SharedTextRunData;
use super::{
    InlineFormattingContext, InlineFormattingContextLayout, InlineItem, TypesetOrientation,
    UnbreakableSegmentUnderConstruction,
};
use crate::fragment_tree::BaseFragmentInfo;

/// The character painted at the truncation point of a line.
const ELLIPSIS_CHARACTER: char = '\u{2026}';

/// The truncation-affecting computed style of the block container that owns the
/// inline formatting context currently being laid out.
struct LineTruncationStyle {
    /// Whether the `text-overflow` inline-end side is `ellipsis`, which truncates
    /// every overflowing line of this block container.
    text_overflow_ellipsis: bool,

    /// The maximum number of lines when `line-clamp` is active, otherwise `None`.
    clamp_max_lines: Option<usize>,

    /// Whether the `line-clamp` clamp point should paint an ellipsis character.
    clamp_wants_ellipsis_glyph: bool,
}

/// Read the truncation style of a block container. Returns `None` when neither
/// `text-overflow` nor `line-clamp` can have any effect for this box.
fn line_truncation_style(style: &ComputedValues) -> Option<LineTruncationStyle> {
    // This implementation is limited to horizontal writing modes, where the
    // inline axis is the axis that the ellipsis glyph advances in.
    if style.writing_mode.is_vertical() {
        return None;
    }

    // Both properties only render when the box clips its inline overflow. With
    // `overflow: visible` the content just paints past the content box edge, so
    // there is no truncation point. This matches Chromium.
    let overflow = AxesOverflow::from(style);
    if overflow.x == Overflow::Visible {
        return None;
    }

    // The "second" side of `text-overflow` is the inline-end side when the value
    // was specified with a single side, which is the only case we support.
    let text_overflow = &style.get_text().text_overflow;
    let text_overflow_ellipsis = matches!(text_overflow.second, TextOverflowSide::Ellipsis);

    let line_clamp = style.get_box().get_line_clamp();
    let clamp_max_lines = line_clamp
        .max_lines
        .lines_value()
        .map(|lines| usize::try_from(lines.0.max(1)).unwrap_or(1));
    let clamp_wants_ellipsis_glyph = matches!(line_clamp.block_ellipsis, BlockEllipsis::Ellipsis);

    Some(LineTruncationStyle {
        text_overflow_ellipsis,
        clamp_max_lines,
        clamp_wants_ellipsis_glyph,
    })
}

/// Whether there is any in-flow content after (or, when the item at `index` has
/// not been fully processed yet, starting at) the given index of the inline
/// formatting context's items. This is used to know whether `line-clamp` has more
/// content to clamp away.
fn has_remaining_in_flow_content(
    ifc: &InlineFormattingContext,
    index: usize,
    current_item_fully_processed: bool,
) -> bool {
    let start = if current_item_fully_processed {
        index + 1
    } else {
        index
    };
    let Some(remaining_items) = ifc.inline_items.get(start..) else {
        return false;
    };

    remaining_items.iter().any(|item| match item {
        InlineItem::TextRun(text_run) => !text_run.borrow().text_range.is_empty(),
        InlineItem::Atomic(..) | InlineItem::BlockLevel(..) => true,
        InlineItem::StartInlineBox(..) |
        InlineItem::EndInlineBox(..) |
        InlineItem::OutOfFlowAbsolutelyPositionedBox(..) |
        InlineItem::OutOfFlowFloatBox(..) => false,
    })
}

/// Whether the item loop of the current inline formatting context layout must stop
/// processing items, because `line-clamp` reached its line limit.
pub(super) fn should_stop_processing_for_line_clamp(
    layout: &InlineFormattingContextLayout,
) -> bool {
    layout.line_clamp_stop
}

/// All of the fields of the [`TextRunLineItem`] that got truncated, used to
/// synthesize the ellipsis [`LineItem::TextRun`] so that it is shaped and painted
/// with the style of the text that it replaces.
struct EllipsisRunSource {
    font: FontRef,
    bidi_level: Level,
    orientation: TypesetOrientation,
    run_data: Arc<SharedTextRunData>,
    base_fragment_info: BaseFragmentInfo,
}

/// Find the [`EllipsisRunSource`] from the last text run at or before `anchor_index`
/// (when given), falling back to any text run in the line.
fn find_ellipsis_run_source(
    line_items: &[LineItem],
    anchor_index: Option<usize>,
) -> Option<EllipsisRunSource> {
    let mut candidates = match anchor_index {
        Some(anchor_index) if anchor_index + 1 < line_items.len() => Either::Left(
            line_items[..=anchor_index]
                .iter()
                .rev()
                .chain(line_items.iter().rev()),
        ),
        _ => Either::Right(line_items.iter().rev()),
    };
    candidates.find_map(|item| match item {
        LineItem::TextRun(_, text_run) => Some(EllipsisRunSource {
            font: text_run.font.clone(),
            bidi_level: text_run.bidi_level,
            orientation: text_run.orientation,
            run_data: text_run.text_fragment_run_data.clone(),
            base_fragment_info: text_run.base_fragment_info,
        }),
        _ => None,
    })
}

/// The inline box identifier and character range for the ellipsis text run: the
/// ones of the anchor line item, so that the ellipsis is nested in the same inline
/// boxes as the content that it replaces.
fn ellipsis_identifier_and_range(
    line_items: &[LineItem],
    anchor_index: usize,
) -> Option<(Option<InlineBoxIdentifier>, Range<Utf32CodeUnits>)> {
    match line_items.get(anchor_index)? {
        LineItem::TextRun(identifier, text_run) => {
            Some((*identifier, text_run.character_range_in_dom_node.clone()))
        },
        LineItem::Atomic(identifier, _) => {
            Some((*identifier, Utf32CodeUnits(0)..Utf32CodeUnits(1)))
        },
        LineItem::Tab {
            inline_box_identifier,
            ..
        } => Some((*inline_box_identifier, Utf32CodeUnits(0)..Utf32CodeUnits(1))),
        _ => None,
    }
}

/// Build the shaped text slice for the ellipsis character in the given font.
fn make_ellipsis_slice(font: &FontRef) -> Option<Arc<ShapedTextSlice>> {
    let shaped_text = ShapedText::single_character(font, ELLIPSIS_CHARACTER)?;
    let mut slicer = ShapedTextSlicer::new(shaped_text);
    slicer.slice_until_character_offset(
        Utf32CodeUnits(1),
        TrailingWhiteSpace {
            hangable: Utf32CodeUnits(0),
            removable: Utf32CodeUnits(0),
        },
        false, /* all_white_space */
    )
}

/// Synthesize the [`LineItem::TextRun`] that paints the ellipsis character.
fn make_ellipsis_line_item(
    run_source: Option<EllipsisRunSource>,
    identifier_and_range: Option<(Option<InlineBoxIdentifier>, Range<Utf32CodeUnits>)>,
    ellipsis_slice: Option<Arc<ShapedTextSlice>>,
) -> Option<LineItem> {
    let EllipsisRunSource {
        font,
        bidi_level,
        orientation,
        run_data,
        base_fragment_info,
    } = run_source?;
    let (identifier, character_range) = identifier_and_range?;
    let shaped_text_slice = ellipsis_slice?;

    Some(LineItem::TextRun(
        identifier,
        TextRunLineItem {
            text_fragment_run_data: run_data,
            font,
            bidi_level,
            orientation,
            shaped_text_slice: Some(shaped_text_slice),
            base_fragment_info,
            character_range_in_dom_node: character_range,
            is_empty_for_text_cursor: false,
        },
    ))
}

/// Truncate the line that [`InlineFormattingContextLayout::current_line`] holds,
/// according to the `text-overflow` and `line-clamp` values of the containing
/// block, and possibly stop the rest of the inline formatting context from being
/// laid out when `line-clamp` reaches its line limit.
///
/// This must be called after trailing white space trimming, but before the inline
/// start of the line and the justification adjustment are calculated, so that the
/// line alignment works on the truncated content. `hanging_white_space` is the
/// amount returned by the trailing white space trimming, which is updated when the
/// whitespace-hanging items are truncated away.
pub(super) fn truncate_line_for_text_overflow(
    layout: &mut InlineFormattingContextLayout,
    hanging_white_space: &mut Au,
) {
    if layout.line_clamp_stop || layout.current_line.for_block_level {
        return;
    }

    let truncation_style = {
        let style = layout.containing_block().style;
        line_truncation_style(style)
    };
    let Some(truncation_style) = truncation_style else {
        return;
    };

    // When `line-clamp` is active and this is the last allowed line, stop laying
    // out any further content after this line.
    let at_clamp_line = truncation_style
        .clamp_max_lines
        .is_some_and(|max_lines| layout.line_count_so_far + 1 >= max_lines);
    // Fork (alugue-main): the content after the clamp point can also be only what the
    // pending unbreakable segment holds. That happens when the last allowed line ends
    // because the next word does not fit and the inline items of the formatting context
    // are already exhausted: `finish_last_line` then triggers the soft wrap opportunity
    // (and so this truncation) *after* the item loop, with
    // `current_inline_item_finished == true`, so the items-based check below sees no
    // remaining content. Without looking at the segment, the clamp was skipped and the
    // last word laid out on an extra line (alugue.io: `.ios-phone-card__title` showed 3
    // lines instead of 2).
    let has_content_in_pending_segment = layout
        .current_line_segment
        .line_items
        .iter()
        .any(LineItem::is_in_flow_content);
    let clamping = at_clamp_line
        && (has_content_in_pending_segment
            || has_remaining_in_flow_content(
                layout.ifc,
                layout.current_inline_item_index,
                layout.current_inline_item_finished,
            ));
    if clamping {
        layout.line_clamp_stop = true;
        // Discard any content collected for the next line, so that finishing the
        // last line cannot create a line beyond the clamp point.
        layout.current_line_segment = UnbreakableSegmentUnderConstruction::new();
    }

    if !layout.current_line.has_content {
        return;
    }

    let text_indent = layout.current_line.start_position.inline;
    let available_inline_size = layout.available_line_space();
    let content_advance = layout.current_line.inline_position - *hanging_white_space - text_indent;
    let overflows = content_advance > available_inline_size - text_indent;
    let wants_ellipsis_glyph = (clamping && truncation_style.clamp_wants_ellipsis_glyph) ||
        truncation_style.text_overflow_ellipsis;
    if !overflows && !(clamping && wants_ellipsis_glyph) {
        // The line does not overflow and is not a clamp point, so there is nothing
        // to truncate.
        return;
    }

    // Reserve space for the ellipsis character, so that it always fits at the
    // inline-end edge of the content box.
    let ellipsis_run_source = wants_ellipsis_glyph
        .then(|| find_ellipsis_run_source(&layout.current_line.line_items, None))
        .flatten();
    let ellipsis_slice = ellipsis_run_source
        .as_ref()
        .and_then(|run_source| make_ellipsis_slice(&run_source.font));
    let ellipsis_advance = ellipsis_slice
        .as_ref()
        .map_or(Au::zero(), |slice| slice.total_advance());
    let budget = if overflows {
        available_inline_size - text_indent - ellipsis_advance
    } else {
        // A `line-clamp` clamp point that does not overflow keeps its content and
        // simply gets the ellipsis appended after it.
        content_advance
    };

    // Walk the line items, measuring the advance of every one of them, in the same
    // units that `LineUnderConstruction::inline_position` accumulates. This has to
    // match exactly, otherwise the truncation point would be off; hence padding,
    // border, and margin line items contribute their advances in logical order.
    // Note that the inline-end padding, border, and margin of cloned inline boxes
    // is missing from this walk, because it is only added to `inline_position`
    // right before this function runs and it is never truncated away.
    let mut line_items = std::mem::take(&mut layout.current_line.line_items);
    let mut accumulated_advance = Au::zero();
    let mut saw_truncatable_content = false;
    // The first item that does not fit in the truncation budget: its index, the
    // advance of the content before it, and its own advance.
    let mut cut: Option<(usize, Au, Au)> = None;
    // The advance of all content items after the cut.
    let mut advance_after_cut = Au::zero();

    for (index, item) in line_items.iter().enumerate() {
        let item_advance = match item {
            LineItem::InlineStartBoxPaddingBorderMargin(state) => {
                accumulated_advance += state.pbm_inline_start();
                continue;
            },
            LineItem::InlineEndBoxPaddingBorderMargin(state) => {
                accumulated_advance += state.pbm_inline_end();
                continue;
            },
            // Out-of-flow content takes no space on the line and is not truncated.
            LineItem::Float(..) | LineItem::AbsolutelyPositioned(..) => continue,
            // Do not truncate lines that contain block-level boxes, since their
            // placement does not follow the inline advance of the line.
            LineItem::BlockLevel(..) => break,
            LineItem::TextRun(_, text_run) => {
                let advance = text_run
                    .shaped_text_slice
                    .as_ref()
                    .map_or(Au::zero(), |slice| slice.total_advance());
                saw_truncatable_content |=
                    !text_run.is_empty_for_text_cursor && text_run.shaped_text_slice.is_some();
                advance
            },
            LineItem::Atomic(_, atomic) => {
                saw_truncatable_content = true;
                atomic.size.inline
            },
            LineItem::Tab { advance, .. } => *advance,
        };

        if cut.is_none() && accumulated_advance + item_advance > budget {
            cut = Some((index, accumulated_advance, item_advance));
        }
        if cut.is_some() {
            advance_after_cut += item_advance;
        }
        accumulated_advance += item_advance;
    }

    if !saw_truncatable_content || accumulated_advance.is_zero() {
        layout.current_line.line_items = line_items;
        return;
    }

    let Some((cut_index, advance_before_cut, cut_item_advance)) = cut else {
        // No item had to be cut, so the ellipsis (if any) is appended after the
        // content of the line. This only happens at a `line-clamp` clamp point
        // whose last line does not itself overflow.
        if let Some(anchor_index) = line_items.iter().rposition(|item| {
            matches!(
                item,
                LineItem::TextRun(..) | LineItem::Atomic(..) | LineItem::Tab { .. }
            )
        }) {
            let identifier_and_range = ellipsis_identifier_and_range(&line_items, anchor_index);
            let run_source = find_ellipsis_run_source(&line_items, Some(anchor_index));
            if let Some(ellipsis) =
                make_ellipsis_line_item(run_source, identifier_and_range, ellipsis_slice)
            {
                layout.current_line.inline_position += ellipsis_advance;
                let insertion_index = (anchor_index + 1).min(line_items.len());
                line_items.insert(insertion_index, ellipsis);
            }
        }
        layout.current_line.line_items = line_items;
        return;
    };

    // The inline box identifier and character range that the ellipsis will use come
    // from the item at the cut, so that it is nested in the same inline boxes as the
    // content that it replaces.
    let identifier_and_range = ellipsis_identifier_and_range(&line_items, cut_index);

    // Truncate the text run at the cut, keeping only the glyphs that fit in the
    // budget. Atomic content and tabs at the cut are removed entirely, since they
    // cannot be truncated.
    let new_cut_item_advance = match &mut line_items[cut_index] {
        LineItem::TextRun(_, text_run) => {
            let remaining_advance = (budget - advance_before_cut).max(Au::zero());
            text_run.shaped_text_slice = text_run
                .shaped_text_slice
                .as_ref()
                .and_then(|slice| slice.take_until_advance(remaining_advance));
            text_run
                .shaped_text_slice
                .as_ref()
                .map_or(Au::zero(), |slice| slice.total_advance())
        },
        _ => Au::zero(),
    };

    // Remove every content item after the cut. Padding, border, and margin items
    // stay, so that the nesting of inline boxes remains balanced, and out-of-flow
    // content stays, since it is positioned independently of the line.
    let removed_advance = advance_after_cut +
        if new_cut_item_advance.is_zero() {
            cut_item_advance
        } else {
            Au::zero()
        };
    let mut new_line_items = Vec::with_capacity(line_items.len());
    for (index, item) in line_items.drain(..).enumerate() {
        let is_removed_content = index > cut_index &&
            matches!(
                item,
                LineItem::TextRun(..) | LineItem::Atomic(..) | LineItem::Tab { .. }
            );
        if !is_removed_content {
            new_line_items.push(item);
        }
    }

    // Paint the ellipsis right after the truncated content, with the style of the
    // text that it replaced.
    let run_source = find_ellipsis_run_source(&new_line_items, Some(cut_index));
    if let Some(ellipsis) =
        make_ellipsis_line_item(run_source, identifier_and_range, ellipsis_slice)
    {
        let insertion_index = (cut_index + 1).min(new_line_items.len());
        new_line_items.insert(insertion_index, ellipsis);
    }

    layout.current_line.line_items = new_line_items;
    layout.current_line.inline_position = layout.current_line.inline_position -
        removed_advance -
        (cut_item_advance - new_cut_item_advance) +
        ellipsis_advance;
    // The truncated content is now the end of the line, so any white space that
    // hung past it has been truncated away.
    *hanging_white_space = Au::zero();
    layout.current_line.trailing_hangable_white_space = Au::zero();
    layout.current_line.trailing_removable_white_space = Au::zero();
}
