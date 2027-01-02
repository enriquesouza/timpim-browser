/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Per-scene hybrid of the CPU (`vello_cpu`) and GPU (`vello`) canvas
//! backends, selected only by `dom_canvas_backend = "vello_hybrid"`.
//!
//! Drawing commands for one canvas are buffered here, in the paint
//! thread, until a semantic barrier closes the scene (`GetImageData`,
//! `UpdateImage`, `PutImageData`, `SetImageKey`, a cross-canvas
//! `read_pixels`, ...). The buffered scene is scored without
//! rasterizing anything; provably light scenes replay on the CPU
//! backend and everything else replays on the GPU backend, exactly as
//! the `vello_gpu` default does today. Both `CanvasData`s stay alive
//! (dual residence) so switching only copies the last synced pixels
//! and replays the mirrored clip stack; switches happen only at
//! scene boundaries, before the pending scene is applied anywhere,
//! so no command is ever rasterized twice or lost.
//!
//! Safety sketch ("never worse than GPU-always by more than the
//! measured light-scene delta"): the CPU is chosen only inside the
//! region anchored by the in-browser A/B in
//! `docs/timpim-rust-gpu-roadmap.md` (1024x768: light scene CPU
//! 4.7 ms vs GPU 6.4 ms; heavy scene CPU 24.0 ms vs GPU 19.2 ms).
//! A scene scored heavy moves to the GPU immediately (the dwell
//! hysteresis below only delays *returning* to the CPU). The extra
//! work versus GPU-always is bounded: scoring is arithmetic over the
//! buffered commands, replay only re-encodes at most
//! `MAX_PENDING_COMMANDS` commands (encoding a `vello::Scene` does
//! not rasterize), and a switch copies at most `CPU_MAX_AREA`
//! pixels. Any doubt in the score (non-finite geometry, oversized
//! canvas) resolves to the GPU, i.e. to today's default behavior.

use euclid::default::{Rect, Size2D, Transform2D};
use kurbo::Shape as _;
use paint_api::CrossProcessPaintApi;
use pixels::Snapshot;
use profile_traits::mem::Report;
use servo_base::Epoch;
use servo_canvas_traits::canvas::*;
use webrender_api::ImageKey;

use crate::backend::GenericDrawTarget;
use crate::canvas_data::CanvasData;
use crate::vello_cpu_backend::VelloCPUDrawTarget;
use crate::vello_gpu_backend::VelloGPUDrawTarget;

/// Score at or below which a closed scene may run on the CPU. One
/// score unit is roughly one path element at the reference area
/// (1024x768, the measured A/B anchor); the
/// light A/B anchor (2.5k circles, each a path of ~8 elements, where
/// the CPU already beats the GPU) sits near this value, while the
/// heavy anchor (~16k paths) is several times above it. The limit is
/// deliberately not scaled up for larger canvases.
const CPU_SCORE_LIMIT: f64 = 20_000.0;

/// Largest canvas (in pixels) ever assigned to the CPU. Bounds both
/// the CPU fill cost and the O(area) pixel copy of a backend switch
/// to about 4 MiB.
const CPU_MAX_AREA: u64 = 1024 * 1024;

/// Scenes that must complete on the GPU before a light scene may
/// switch back to the CPU. Switching CPU -> GPU for a heavy scene
/// is never delayed by this dwell.
const MIN_DWELL_SCENES: u32 = 3;

/// Caps on the buffered (not yet decided) scene. Exceeding any cap
/// commits the scene to the scored backend and streams the rest of
/// the scene directly, so a scene without barriers cannot grow
/// without bound and light scenes are the only ones that ever wait.
const MAX_PENDING_COMMANDS: usize = 4096;
const MAX_PENDING_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HybridBackend {
    Cpu,
    Gpu,
}

fn finite_area(width: f64, height: f64) -> f64 {
    let area = width.abs() * height.abs();
    if area.is_finite() {
        area
    } else {
        f64::INFINITY
    }
}

fn transformed_area(rect: &Rect<f64>, transform: Transform2D<f64>) -> f64 {
    let transformed = transform.outer_transformed_rect(rect);
    finite_area(transformed.size.width, transformed.size.height)
}

/// Cost of one path: its element count, weighted by how much of the
/// canvas its (transformed) control box covers.
fn path_score(path: &Path, transform: Transform2D<f64>, canvas_area: f64) -> f64 {
    let elements = path.0.elements().len();
    if elements == 0 {
        return 0.0;
    }
    let coverage = transformed_area(&path.bounding_box(), transform) / canvas_area.max(1.0);
    elements as f64 * (1.0 + coverage)
}

fn style_multiplier(style: &FillOrStrokeStyle) -> f64 {
    match style {
        FillOrStrokeStyle::Color(_) => 1.0,
        FillOrStrokeStyle::LinearGradient(_) | FillOrStrokeStyle::RadialGradient(_) => 1.5,
        // A pattern fill first copies the source surface into the
        // backend (per fill), then tiles it.
        FillOrStrokeStyle::Surface(surface) => {
            2.0 + (surface.surface_size.width as f64 * surface.surface_size.height as f64)
                / 65_536.0
        },
    }
}

fn composition_multiplier(composition_options: &CompositionOptions) -> f64 {
    // Anything but SourceOver pushes a full-canvas blend layer in
    // both backends, adding roughly one canvas-sized pass.
    if composition_options.composition_operation
        == CompositionOrBlending::Composition(CompositionStyle::SourceOver)
    {
        1.0
    } else {
        2.0
    }
}

fn text_score(text_runs: &[TextRun]) -> f64 {
    // One glyph rasterizes like a small path (~16 elements) scaled
    // by its em size relative to 16pt.
    text_runs
        .iter()
        .map(|run| {
            run.glyphs_and_positions.len() as f64
                * 16.0
                * (run.pt_size as f64 / 16.0).clamp(0.5, 4.0)
        })
        .sum()
}

/// Estimated raster cost of one command, in the score units of
/// [`CPU_SCORE_LIMIT`]. Pure arithmetic over the command's own
/// geometry; barrier commands score zero. `canvas_area` is in
/// pixels. Encoding cost is ignored: both backends only rasterize
/// at the next sync, so the score models that sync.
pub(crate) fn command_score(command: &CanvasCommand, canvas_area: f64) -> f64 {
    match command {
        CanvasCommand::FillPath(style, path, _, _, composition_options, transform) => {
            path_score(path, *transform, canvas_area)
                * style_multiplier(style)
                * composition_multiplier(composition_options)
        },
        CanvasCommand::StrokePath(path, style, line_options, _, composition_options, transform) => {
            // Stroking expands the path outline; dashes multiply the
            // number of expanded segments again.
            let dash_factor = if line_options.dash.is_empty() {
                1.0
            } else {
                2.0
            };
            path_score(path, *transform, canvas_area)
                * 2.0
                * dash_factor
                * style_multiplier(style)
                * composition_multiplier(composition_options)
        },
        CanvasCommand::ClipPath(path, _, transform) => path_score(path, *transform, canvas_area),
        CanvasCommand::FillRect(rect, style, _, composition_options, transform) => {
            transformed_area(&rect.cast(), *transform) / 256.0
                * style_multiplier(style)
                * composition_multiplier(composition_options)
        },
        CanvasCommand::StrokeRect(rect, style, line_options, _, composition_options, transform) => {
            let dash_factor = if line_options.dash.is_empty() {
                1.0
            } else {
                2.0
            };
            transformed_area(&rect.cast(), *transform) / 256.0
                * 1.5
                * dash_factor
                * style_multiplier(style)
                * composition_multiplier(composition_options)
        },
        CanvasCommand::ClearRect(rect, transform) => {
            (transformed_area(&rect.cast(), *transform) / 1024.0).max(1.0)
        },
        CanvasCommand::FillText(_, text_runs, style, _, composition_options, _) => {
            text_score(text_runs)
                * style_multiplier(style)
                * composition_multiplier(composition_options)
        },
        CanvasCommand::StrokeText(_, text_runs, style, _, _, composition_options, _) => {
            text_score(text_runs)
                * 1.5
                * style_multiplier(style)
                * composition_multiplier(composition_options)
        },
        CanvasCommand::DrawImage(snapshot, dest_rect, _, _, _, composition_options, transform) => {
            let source_area = snapshot.size().width as f64 * snapshot.size().height as f64;
            (transformed_area(dest_rect, *transform) / 256.0 + source_area / 1024.0)
                * composition_multiplier(composition_options)
        },
        CanvasCommand::DrawEmptyImage(_, dest_rect, _, _, composition_options, transform) => {
            transformed_area(dest_rect, *transform) / 256.0
                * composition_multiplier(composition_options)
        },
        CanvasCommand::PutImageData(rect, _) => {
            rect.size.width as f64 * rect.size.height as f64 / 1024.0
        },
        CanvasCommand::PopClips(clips) => *clips as f64,
        CanvasCommand::ProcessBatchMessages(messages) => messages
            .iter()
            .map(|message| command_score(message, canvas_area))
            .sum(),
        // Barriers close the scene instead of adding drawing work.
        CanvasCommand::Recreate(_)
        | CanvasCommand::Destroy
        | CanvasCommand::SetImageKey(_)
        | CanvasCommand::DrawImageInOther(..)
        | CanvasCommand::GetImageData(..)
        | CanvasCommand::UpdateImage(_) => 0.0,
    }
}

/// Total estimated cost of a buffered scene.
pub(crate) fn scene_score(commands: &[CanvasCommand], canvas_area: f64) -> f64 {
    commands
        .iter()
        .map(|command| command_score(command, canvas_area))
        .sum()
}

/// Decide the backend for one closed scene. Pure, so the heuristic
/// is unit-testable without a GPU. `scenes_on_current` counts the
/// scenes completed on `current` since the last switch.
pub(crate) fn choose_backend(
    score: f64,
    canvas_area: u64,
    current: HybridBackend,
    scenes_on_current: u32,
) -> HybridBackend {
    let wants_cpu = score.is_finite() && score <= CPU_SCORE_LIMIT && canvas_area <= CPU_MAX_AREA;
    match (current, wants_cpu) {
        (HybridBackend::Cpu, true) | (HybridBackend::Gpu, false) => current,
        // Heavy scene while on the CPU: move to the GPU now; the
        // dwell must never keep a heavy scene on the slower backend.
        (HybridBackend::Cpu, false) => HybridBackend::Gpu,
        // Light scene while on the GPU: switch only once the dwell
        // has passed, so alternating scenes do not thrash the
        // O(area) migration copy.
        (HybridBackend::Gpu, true) => {
            if scenes_on_current >= MIN_DWELL_SCENES {
                HybridBackend::Cpu
            } else {
                HybridBackend::Gpu
            }
        },
    }
}

/// Rough heap size of a buffered command, for the pending-bytes cap.
fn estimated_pending_bytes(command: &CanvasCommand) -> usize {
    match command {
        CanvasCommand::DrawImage(snapshot, ..) | CanvasCommand::PutImageData(_, snapshot) => {
            (snapshot.size().width as usize * snapshot.size().height as usize * 4)
                .saturating_add(256)
        },
        CanvasCommand::FillPath(_, path, ..)
        | CanvasCommand::StrokePath(path, ..)
        | CanvasCommand::ClipPath(path, ..) => path
            .0
            .elements()
            .len()
            .saturating_mul(32)
            .saturating_add(256),
        CanvasCommand::FillText(_, text_runs, ..) | CanvasCommand::StrokeText(_, text_runs, ..) => {
            text_runs
                .iter()
                .map(|run| run.glyphs_and_positions.len().saturating_mul(16))
                .sum::<usize>()
                .saturating_add(256)
        },
        CanvasCommand::ProcessBatchMessages(messages) => messages
            .iter()
            .map(estimated_pending_bytes)
            .fold(0usize, usize::saturating_add),
        _ => 256,
    }
}

/// Apply one buffered drawing command to a concrete backend. This
/// mirrors the drawing arms of
/// `CanvasPaintThread::process_command`, but over a `CanvasData`
/// directly so the hybrid can replay onto either resident backend.
fn execute_buffered_command<DrawTarget: GenericDrawTarget>(
    canvas_data: &mut CanvasData<DrawTarget>,
    command: CanvasCommand,
) {
    match command {
        CanvasCommand::FillRect(rect, style, shadow_options, composition_options, transform) => {
            canvas_data.fill_rect(&rect, style, shadow_options, composition_options, transform)
        },
        CanvasCommand::StrokeRect(
            rect,
            style,
            line_options,
            shadow_options,
            composition_options,
            transform,
        ) => canvas_data.stroke_rect(
            &rect,
            style,
            line_options,
            shadow_options,
            composition_options,
            transform,
        ),
        CanvasCommand::ClearRect(rect, transform) => canvas_data.clear_rect(&rect, transform),
        CanvasCommand::FillPath(
            style,
            path,
            fill_rule,
            shadow_options,
            composition_options,
            transform,
        ) => canvas_data.fill_path(
            &path,
            fill_rule,
            style,
            shadow_options,
            composition_options,
            transform,
        ),
        CanvasCommand::StrokePath(
            path,
            style,
            line_options,
            shadow_options,
            composition_options,
            transform,
        ) => canvas_data.stroke_path(
            &path,
            style,
            line_options,
            shadow_options,
            composition_options,
            transform,
        ),
        CanvasCommand::FillText(
            text_bounds,
            text_runs,
            style,
            shadow_options,
            composition_options,
            transform,
        ) => canvas_data.fill_text(
            text_bounds,
            text_runs,
            style,
            shadow_options,
            composition_options,
            transform,
        ),
        CanvasCommand::StrokeText(
            text_bounds,
            text_runs,
            style,
            line_options,
            shadow_options,
            composition_options,
            transform,
        ) => canvas_data.stroke_text(
            text_bounds,
            text_runs,
            style,
            line_options,
            shadow_options,
            composition_options,
            transform,
        ),
        CanvasCommand::ClipPath(path, fill_rule, transform) => {
            canvas_data.clip_path(&path, fill_rule, transform)
        },
        CanvasCommand::PopClips(clips) => canvas_data.pop_clips(clips),
        CanvasCommand::DrawImage(
            snapshot,
            dest_rect,
            source_rect,
            smoothing_enabled,
            shadow_options,
            composition_options,
            transform,
        ) => canvas_data.draw_image(
            snapshot.to_owned(),
            dest_rect,
            source_rect,
            smoothing_enabled,
            shadow_options,
            composition_options,
            transform,
        ),
        CanvasCommand::DrawEmptyImage(
            image_size,
            dest_rect,
            source_rect,
            shadow_options,
            composition_options,
            transform,
        ) => canvas_data.draw_image(
            Snapshot::cleared(image_size),
            dest_rect,
            source_rect,
            false,
            shadow_options,
            composition_options,
            transform,
        ),
        CanvasCommand::PutImageData(rect, snapshot) => {
            canvas_data.put_image_data(snapshot.to_owned(), rect)
        },
        CanvasCommand::ProcessBatchMessages(messages) => {
            for message in messages {
                execute_buffered_command(canvas_data, message);
            }
        },
        // Barriers are handled by `HybridCanvas` itself and never
        // enter the pending buffer.
        CanvasCommand::Recreate(_)
        | CanvasCommand::Destroy
        | CanvasCommand::SetImageKey(_)
        | CanvasCommand::DrawImageInOther(..)
        | CanvasCommand::GetImageData(..)
        | CanvasCommand::UpdateImage(_) => {
            log::warn!("barrier command in hybrid pending buffer; ignoring");
        },
    }
}

/// One hybrid canvas: GPU always resident, CPU allocated lazily only when a
/// light scene selects it on a canvas with `area <= CPU_MAX_AREA`, plus the
/// buffered scene that has not been decided yet.
pub(crate) struct HybridCanvas {
    cpu: Option<Box<CanvasData<VelloCPUDrawTarget>>>,
    gpu: Box<CanvasData<VelloGPUDrawTarget>>,
    paint_api: CrossProcessPaintApi,
    active: HybridBackend,
    pending: Vec<CanvasCommand>,
    pending_score: f64,
    pending_bytes: usize,
    /// The current scene exceeded a pending cap and was committed;
    /// its remaining commands execute directly on `active`.
    streaming: bool,
    /// Clip stack as of the last applied command, mirrored because
    /// the backends store clips in incompatible private forms and a
    /// switch must replay them on the newly active backend.
    clips: Vec<(Path, FillRule, Transform2D<f64>)>,
    cpu_clip_depth: usize,
    gpu_clip_depth: usize,
    scenes_on_active: u32,
}

impl HybridCanvas {
    pub(crate) fn new(size: Size2D<u64>, paint_api: CrossProcessPaintApi) -> Self {
        Self {
            // Allocate the CPU draw target lazily so large/4K canvases never pay
            // for an unused CPU pixmap and RenderContext.
            cpu: None,
            gpu: Box::new(CanvasData::new(size, paint_api.clone())),
            paint_api,
            // Start on the GPU so a hybrid canvas is identical to
            // the `vello_gpu` default until a closed light scene
            // proves the CPU worthwhile. The dwell starts satisfied
            // so that first light scene may switch immediately (the
            // canvas is still blank, so the copy is trivial).
            active: HybridBackend::Gpu,
            pending: Vec::new(),
            pending_score: 0.0,
            pending_bytes: 0,
            streaming: false,
            clips: Vec::new(),
            cpu_clip_depth: 0,
            gpu_clip_depth: 0,
            scenes_on_active: MIN_DWELL_SCENES,
        }
    }

    fn canvas_area(&self) -> u64 {
        let size = self.gpu.size();
        size.width as u64 * size.height as u64
    }

    fn active_clip_depth_mut(&mut self) -> &mut usize {
        match self.active {
            HybridBackend::Cpu => &mut self.cpu_clip_depth,
            HybridBackend::Gpu => &mut self.gpu_clip_depth,
        }
    }

    /// Buffer one drawing command, committing the scene early (and
    /// streaming the rest) if a pending cap is exceeded.
    fn push_command(&mut self, command: CanvasCommand) {
        if self.streaming {
            self.apply_to_active(command);
            return;
        }
        self.pending_score += command_score(&command, self.canvas_area() as f64);
        self.pending_bytes = self
            .pending_bytes
            .saturating_add(estimated_pending_bytes(&command));
        self.pending.push(command);
        if self.pending_score > CPU_SCORE_LIMIT
            || self.pending.len() >= MAX_PENDING_COMMANDS
            || self.pending_bytes >= MAX_PENDING_BYTES
        {
            self.commit_pending();
            self.streaming = true;
        }
    }

    /// Decide the pending scene's backend, switch if needed, and
    /// replay the buffered commands onto the active backend.
    fn commit_pending(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        // Recompute from the buffered commands themselves (the
        // incremental `pending_score` only drives the early-commit
        // cap in `push_command`).
        let choice = choose_backend(
            scene_score(&self.pending, self.canvas_area() as f64),
            self.canvas_area(),
            self.active,
            self.scenes_on_active,
        );
        self.switch_backend(choice);
        for command in std::mem::take(&mut self.pending) {
            self.apply_to_active(command);
        }
        self.pending_score = 0.0;
        self.pending_bytes = 0;
    }

    /// Close the current scene at a barrier: commit anything
    /// pending and re-arm buffering (and the dwell counter) for the
    /// next scene.
    fn flush_scene(&mut self) {
        let had_scene = !self.pending.is_empty() || self.streaming;
        self.commit_pending();
        self.streaming = false;
        if had_scene {
            self.scenes_on_active = self.scenes_on_active.saturating_add(1);
        }
    }

    fn apply_to_active(&mut self, command: CanvasCommand) {
        self.note_clip_effect(&command);
        match self.active {
            HybridBackend::Cpu => {
                if let Some(cpu) = self.cpu.as_mut() {
                    execute_buffered_command(cpu, command);
                } else {
                    execute_buffered_command(&mut self.gpu, command);
                }
            },
            HybridBackend::Gpu => execute_buffered_command(&mut self.gpu, command),
        }
    }

    /// Keep `clips` and the active backend's clip depth in step with
    /// a command that is about to be applied.
    fn note_clip_effect(&mut self, command: &CanvasCommand) {
        match command {
            CanvasCommand::ClipPath(path, fill_rule, transform) => {
                self.clips
                    .push((path.clone(), fill_rule.clone(), *transform));
                *self.active_clip_depth_mut() += 1;
            },
            CanvasCommand::PopClips(clips) => {
                for _ in 0..*clips {
                    self.clips.pop();
                }
                let depth = self.active_clip_depth_mut();
                *depth = depth.saturating_sub(*clips);
            },
            // Both backends drop their whole clip stack when a
            // clear covers the unclipped viewport; mirror that.
            CanvasCommand::ClearRect(rect, transform) => {
                if self.is_viewport_cleared(rect, *transform) {
                    self.clips.clear();
                    *self.active_clip_depth_mut() = 0;
                }
            },
            CanvasCommand::ProcessBatchMessages(messages) => {
                for message in messages {
                    self.note_clip_effect(message);
                }
            },
            _ => {},
        }
    }

    /// The backends' viewport-clear test, replicated over the
    /// mirrored clip stack (see `is_viewport_cleared` in both
    /// backends, which are identical).
    fn is_viewport_cleared(&self, rect: &Rect<f32>, transform: Transform2D<f64>) -> bool {
        let transformed_rect = transform.outer_transformed_rect(&rect.cast());
        if transformed_rect.is_empty() {
            return false;
        }
        let viewport: Rect<f64> = Rect::from_size(self.gpu.size().cast());
        let Some(clip) = self
            .clips
            .iter()
            .try_fold(viewport, |acc, (path, _, clip_transform)| {
                let mut bez = path.0.clone();
                bez.apply_affine((*clip_transform).into());
                acc.intersection(&bez.bounding_box().into())
            })
        else {
            return false;
        };
        transformed_rect.contains_rect(&viewport) && clip.contains_rect(&viewport)
    }

    /// Move residency to `to`: sync the active backend, copy its
    /// pixels into the inactive one, replay the mirrored clips,
    /// and hand over the WebRender image key without deleting the
    /// image. Only called at scene boundaries, when the pending
    /// scene has not been applied anywhere yet; the `read_pixels`
    /// below is the sync, so no encoded drawing is lost. A failed
    /// GPU render keeps the previous frame, exactly as in the pure
    /// GPU backend, and that frame is what migrates.
    fn switch_backend(&mut self, to: HybridBackend) {
        if to == self.active {
            return;
        }
        if to == HybridBackend::Cpu && self.canvas_area() > CPU_MAX_AREA {
            return;
        }
        let snapshot = match self.active {
            HybridBackend::Cpu => {
                let Some(cpu) = self.cpu.as_mut() else {
                    self.active = HybridBackend::Gpu;
                    return;
                };
                cpu.read_pixels(None)
            },
            HybridBackend::Gpu => self.gpu.read_pixels(None),
        };
        match to {
            HybridBackend::Cpu => {
                let size = self.gpu.size().cast();
                let paint_api = self.paint_api.clone();
                let cpu = self
                    .cpu
                    .get_or_insert_with(|| Box::new(CanvasData::new(size, paint_api)));
                Self::prepare_inactive(cpu, &mut self.cpu_clip_depth, snapshot, &self.clips);
                let image_key = self.gpu.take_image_key();
                cpu.adopt_image_key(image_key);
            },
            HybridBackend::Gpu => {
                let Some(cpu) = self.cpu.as_mut() else {
                    self.active = HybridBackend::Gpu;
                    return;
                };
                Self::prepare_inactive(
                    &mut self.gpu,
                    &mut self.gpu_clip_depth,
                    snapshot,
                    &self.clips,
                );
                let image_key = cpu.take_image_key();
                self.gpu.adopt_image_key(image_key);
            },
        }
        self.active = to;
        self.scenes_on_active = 0;
    }

    fn prepare_inactive<DrawTarget: GenericDrawTarget>(
        canvas_data: &mut CanvasData<DrawTarget>,
        clip_depth: &mut usize,
        snapshot: Snapshot,
        clips: &[(Path, FillRule, Transform2D<f64>)],
    ) {
        // Drop whatever clip stack this backend kept from its last
        // residency, write the synced pixels unclipped
        // (`copy_surface` ignores clips in both backends), then
        // replay the mirrored stack.
        if *clip_depth > 0 {
            canvas_data.pop_clips(*clip_depth);
            *clip_depth = 0;
        }
        let snapshot_size = snapshot.size();
        if !snapshot_size.is_empty() {
            canvas_data.put_image_data(snapshot, Rect::from_size(snapshot_size));
        }
        for (path, fill_rule, transform) in clips {
            canvas_data.clip_path(path, fill_rule.clone(), *transform);
            *clip_depth += 1;
        }
    }
}

/// The `Canvas` interface of `canvas_paint_thread`, mirrored so the
/// hybrid drops in behind the existing dispatch without changing
/// it. Drawing calls are re-wrapped as `CanvasCommand`s and
/// buffered; barriers flush the scene first, then act on the
/// active backend, preserving command order in all cases
/// (including cross-canvas `DrawImageInOther`, whose source
/// `read_pixels` and destination `draw_image` go through here).
impl HybridCanvas {
    pub(crate) fn collect_memory_report(
        &self,
        canvas_id: CanvasId,
        ops: &mut malloc_size_of::MallocSizeOfOps,
    ) -> Vec<Report> {
        let mut reports = self.gpu.collect_memory_report(canvas_id, ops);
        if let Some(cpu) = &self.cpu {
            reports.extend(cpu.collect_memory_report(canvas_id, ops));
        }
        reports
    }

    pub(crate) fn set_image_key(&mut self, image_key: ImageKey) {
        self.flush_scene();
        match self.active {
            HybridBackend::Cpu => {
                if let Some(cpu) = self.cpu.as_mut() {
                    cpu.set_image_key(image_key);
                } else {
                    self.gpu.set_image_key(image_key);
                }
            },
            HybridBackend::Gpu => self.gpu.set_image_key(image_key),
        }
    }

    pub(crate) fn pop_clips(&mut self, clips: usize) {
        self.push_command(CanvasCommand::PopClips(clips));
    }

    pub(crate) fn fill_text(
        &mut self,
        text_bounds: Rect<f64>,
        text_runs: Vec<TextRun>,
        fill_or_stroke_style: FillOrStrokeStyle,
        shadow_options: ShadowOptions,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.push_command(CanvasCommand::FillText(
            text_bounds,
            text_runs,
            fill_or_stroke_style,
            shadow_options,
            composition_options,
            transform,
        ));
    }

    pub(crate) fn stroke_text(
        &mut self,
        text_bounds: Rect<f64>,
        text_runs: Vec<TextRun>,
        fill_or_stroke_style: FillOrStrokeStyle,
        line_options: LineOptions,
        shadow_options: ShadowOptions,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.push_command(CanvasCommand::StrokeText(
            text_bounds,
            text_runs,
            fill_or_stroke_style,
            line_options,
            shadow_options,
            composition_options,
            transform,
        ));
    }

    pub(crate) fn fill_rect(
        &mut self,
        rect: &Rect<f32>,
        style: FillOrStrokeStyle,
        shadow_options: ShadowOptions,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.push_command(CanvasCommand::FillRect(
            *rect,
            style,
            shadow_options,
            composition_options,
            transform,
        ));
    }

    pub(crate) fn stroke_rect(
        &mut self,
        rect: &Rect<f32>,
        style: FillOrStrokeStyle,
        line_options: LineOptions,
        shadow_options: ShadowOptions,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.push_command(CanvasCommand::StrokeRect(
            *rect,
            style,
            line_options,
            shadow_options,
            composition_options,
            transform,
        ));
    }

    pub(crate) fn fill_path(
        &mut self,
        path: &Path,
        fill_rule: FillRule,
        style: FillOrStrokeStyle,
        shadow_options: ShadowOptions,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.push_command(CanvasCommand::FillPath(
            style,
            path.clone(),
            fill_rule,
            shadow_options,
            composition_options,
            transform,
        ));
    }

    pub(crate) fn stroke_path(
        &mut self,
        path: &Path,
        style: FillOrStrokeStyle,
        line_options: LineOptions,
        shadow_options: ShadowOptions,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.push_command(CanvasCommand::StrokePath(
            path.clone(),
            style,
            line_options,
            shadow_options,
            composition_options,
            transform,
        ));
    }

    pub(crate) fn clear_rect(&mut self, rect: &Rect<f32>, transform: Transform2D<f64>) {
        self.push_command(CanvasCommand::ClearRect(*rect, transform));
    }

    pub(crate) fn draw_image(
        &mut self,
        snapshot: Snapshot,
        dest_rect: Rect<f64>,
        source_rect: Rect<f64>,
        smoothing_enabled: bool,
        shadow_options: ShadowOptions,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.push_command(CanvasCommand::DrawImage(
            snapshot.into_shared(),
            dest_rect,
            source_rect,
            smoothing_enabled,
            shadow_options,
            composition_options,
            transform,
        ));
    }

    pub(crate) fn read_pixels(&mut self, read_rect: Option<Rect<u32>>) -> Snapshot {
        self.flush_scene();
        match self.active {
            HybridBackend::Cpu => match self.cpu.as_mut() {
                Some(cpu) => cpu.read_pixels(read_rect),
                None => self.gpu.read_pixels(read_rect),
            },
            HybridBackend::Gpu => self.gpu.read_pixels(read_rect),
        }
    }

    pub(crate) fn clip_path(
        &mut self,
        path: &Path,
        fill_rule: FillRule,
        transform: Transform2D<f64>,
    ) {
        self.push_command(CanvasCommand::ClipPath(path.clone(), fill_rule, transform));
    }

    pub(crate) fn put_image_data(&mut self, snapshot: Snapshot, rect: Rect<u32>) {
        self.flush_scene();
        match self.active {
            HybridBackend::Cpu => {
                if let Some(cpu) = self.cpu.as_mut() {
                    cpu.put_image_data(snapshot, rect);
                } else {
                    self.gpu.put_image_data(snapshot, rect);
                }
            },
            HybridBackend::Gpu => self.gpu.put_image_data(snapshot, rect),
        }
    }

    pub(crate) fn update_image_rendering(&mut self, canvas_epoch: Option<Epoch>) {
        self.flush_scene();
        match self.active {
            HybridBackend::Cpu => {
                if let Some(cpu) = self.cpu.as_mut() {
                    cpu.update_image_rendering(canvas_epoch);
                } else {
                    self.gpu.update_image_rendering(canvas_epoch);
                }
            },
            HybridBackend::Gpu => self.gpu.update_image_rendering(canvas_epoch),
        }
    }

    pub(crate) fn recreate(&mut self, size: Option<Size2D<u64>>) {
        // Resizing/resetting discards the buffered scene, matching
        // the script side, which discards its own buffer on
        // resize/reset before sending `Recreate`.
        self.pending.clear();
        self.pending_score = 0.0;
        self.pending_bytes = 0;
        self.streaming = false;
        self.clips.clear();
        self.cpu_clip_depth = 0;
        self.gpu_clip_depth = 0;
        self.scenes_on_active = MIN_DWELL_SCENES;
        // Only the active backend holds the image key, so only its
        // `recreate` updates WebRender; the other's is a no-op
        // there, as today. The active backend is kept across a
        // recreate, preserving the current pixel fingerprint.
        if let Some(cpu) = self.cpu.as_mut() {
            let exceeds_cpu_max = size.is_some_and(|new_size| {
                new_size.width.saturating_mul(new_size.height) > CPU_MAX_AREA
            });
            if self.active == HybridBackend::Gpu && exceeds_cpu_max {
                self.cpu = None;
            } else {
                cpu.recreate(size);
            }
        }
        self.gpu.recreate(size);
    }
}

#[cfg(test)]
mod tests {
    use style::color::AbsoluteColor;

    use super::*;

    /// Canvas area of the measured A/B anchor (1024x768).
    const REFERENCE_AREA: f64 = 1024.0 * 768.0;

    fn source_over() -> CompositionOptions {
        CompositionOptions {
            alpha: 1.0,
            composition_operation: CompositionOrBlending::Composition(CompositionStyle::SourceOver),
        }
    }

    fn no_shadow() -> ShadowOptions {
        ShadowOptions {
            offset_x: 0.0,
            offset_y: 0.0,
            blur: 0.0,
            color: AbsoluteColor::srgb_legacy(0, 0, 0, 0.0),
        }
    }

    fn solid() -> FillOrStrokeStyle {
        FillOrStrokeStyle::Color(AbsoluteColor::srgb_legacy(200, 30, 40, 1.0))
    }

    fn line_options(dash: Vec<f32>) -> LineOptions {
        LineOptions {
            width: 1.0,
            cap_style: LineCapStyle::Butt,
            join_style: LineJoinStyle::Miter,
            miter_limit: 10.0,
            dash,
            dash_offset: 0.0,
        }
    }

    fn triangle_path() -> Path {
        Path::from_svg("M0 0 L10 0 L10 10 Z")
    }

    #[test]
    fn light_scene_chooses_cpu_after_dwell() {
        let commands = vec![CanvasCommand::FillRect(
            Rect::from_size(Size2D::new(8.0f32, 8.0f32)),
            solid(),
            no_shadow(),
            source_over(),
            Transform2D::identity(),
        )];
        let score = scene_score(&commands, REFERENCE_AREA);
        assert!(score <= CPU_SCORE_LIMIT, "unexpected score {score}");
        assert_eq!(
            choose_backend(
                score,
                REFERENCE_AREA as u64,
                HybridBackend::Gpu,
                MIN_DWELL_SCENES
            ),
            HybridBackend::Cpu
        );
    }

    #[test]
    fn dwell_blocks_returning_to_cpu_but_never_leaving_it() {
        // A light scene right after a switch stays on the GPU...
        assert_eq!(
            choose_backend(0.0, REFERENCE_AREA as u64, HybridBackend::Gpu, 1),
            HybridBackend::Gpu
        );
        // ...but a heavy scene leaves the CPU immediately.
        assert_eq!(
            choose_backend(
                CPU_SCORE_LIMIT + 1.0,
                REFERENCE_AREA as u64,
                HybridBackend::Cpu,
                0
            ),
            HybridBackend::Gpu
        );
    }

    #[test]
    fn oversized_canvas_and_doubtful_scores_choose_gpu() {
        assert_eq!(
            choose_backend(0.0, CPU_MAX_AREA + 1, HybridBackend::Gpu, MIN_DWELL_SCENES),
            HybridBackend::Gpu
        );
        assert_eq!(
            choose_backend(
                f64::INFINITY,
                REFERENCE_AREA as u64,
                HybridBackend::Cpu,
                MIN_DWELL_SCENES
            ),
            HybridBackend::Gpu
        );
        assert_eq!(
            choose_backend(
                f64::NAN,
                REFERENCE_AREA as u64,
                HybridBackend::Cpu,
                MIN_DWELL_SCENES
            ),
            HybridBackend::Gpu
        );
    }

    #[test]
    fn strokes_and_dashes_cost_more_than_fills() {
        let fill = CanvasCommand::FillPath(
            solid(),
            triangle_path(),
            FillRule::Nonzero,
            no_shadow(),
            source_over(),
            Transform2D::identity(),
        );
        let stroke = CanvasCommand::StrokePath(
            triangle_path(),
            solid(),
            line_options(Vec::new()),
            no_shadow(),
            source_over(),
            Transform2D::identity(),
        );
        let dashed = CanvasCommand::StrokePath(
            triangle_path(),
            solid(),
            line_options(vec![2.0, 2.0]),
            no_shadow(),
            source_over(),
            Transform2D::identity(),
        );
        let fill_score = command_score(&fill, REFERENCE_AREA);
        let stroke_score = command_score(&stroke, REFERENCE_AREA);
        let dashed_score = command_score(&dashed, REFERENCE_AREA);
        assert!(fill_score > 0.0);
        assert!(stroke_score > fill_score);
        assert!(dashed_score > stroke_score);
    }

    #[test]
    fn empty_path_and_barriers_score_zero() {
        let empty_fill = CanvasCommand::FillPath(
            solid(),
            Path::new(),
            FillRule::Nonzero,
            no_shadow(),
            source_over(),
            Transform2D::identity(),
        );
        assert_eq!(command_score(&empty_fill, REFERENCE_AREA), 0.0);
        assert_eq!(
            command_score(&CanvasCommand::UpdateImage(None), REFERENCE_AREA),
            0.0
        );
        assert_eq!(
            scene_score(
                &[empty_fill, CanvasCommand::UpdateImage(None)],
                REFERENCE_AREA
            ),
            0.0
        );
    }
}
