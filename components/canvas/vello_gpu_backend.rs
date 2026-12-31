/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A GPU canvas backend built on `vello` (wgpu → Metal/Vulkan/DX12),
//! alongside the CPU `vello_cpu` backend. Drawing commands accumulate in a
//! `vello::Scene`; when pixels are needed the scene is rendered to an
//! offscreen texture and read back, mirroring the state machine of
//! [`crate::vello_cpu_backend::VelloCPUDrawTarget`] so both backends agree
//! on canvas semantics.

use std::sync::{Arc, Mutex, OnceLock, mpsc};

use euclid::default::{Point2D, Rect, Size2D, Transform2D};
use kurbo::Shape;
use malloc_size_of::MallocSizeOf;
use paint_api::SerializableImageData;
use pixels::{Snapshot, SnapshotAlphaMode, SnapshotPixelFormat};
use profile_traits::mem::ReportKind;
use servo_base::generic_channel::GenericSharedMemory;
use servo_canvas_traits::canvas::{
    CompositionOptions, CompositionOrBlending, CompositionStyle, FillOrStrokeStyle, FillRule,
    LineOptions, Path, ShadowOptions, TextRun,
};
use vello::{kurbo, peniko};
use webrender_api::{ImageDescriptor, ImageDescriptorFlags};

use crate::backend::{CanvasStoreSizesPerType, Convert, GenericDrawTarget};
use crate::canvas_data::Filter;
use crate::vello_cpu_backend::SHARED_FONT_CACHE;

/// The wgpu device, queue and vello renderer shared by every GPU canvas.
/// Created lazily on first use and kept for the rest of the process:
/// dropping wgpu objects during thread-local teardown can re-enter
/// wgpu-core's own thread-locals after they are destroyed.
struct GpuShared {
    device: vello::wgpu::Device,
    queue: vello::wgpu::Queue,
    renderer: vello::Renderer,
}

static GPU_SHARED: OnceLock<Mutex<Option<GpuShared>>> = OnceLock::new();

fn create_gpu_shared() -> Option<GpuShared> {
    use vello::wgpu;

    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        display: None,
        backends: wgpu::Backends::from_env().unwrap_or_default(),
        flags: wgpu::InstanceFlags::from_build_config().with_env(),
        memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
        backend_options: wgpu::BackendOptions::from_env_or_default(),
    });
    let adapter = pollster::block_on(wgpu::util::initialize_adapter_from_env_or_default(
        &instance, None,
    ))
    .inspect_err(|error| log::warn!("No wgpu adapter for GPU canvas: {error}"))
    .ok()?;
    let features = adapter.features();
    let maybe_features = wgpu::Features::CLEAR_TEXTURE | wgpu::Features::PIPELINE_CACHE;
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("servo canvas (vello)"),
        required_features: features & maybe_features,
        required_limits: wgpu::Limits::default(),
        ..Default::default()
    }))
    .inspect_err(|error| log::warn!("No wgpu device for GPU canvas: {error}"))
    .ok()?;
    let renderer = vello::Renderer::new(
        &device,
        vello::RendererOptions {
            antialiasing_support: vello::AaSupport {
                area: true,
                msaa8: false,
                msaa16: false,
            },
            ..Default::default()
        },
    )
    .inspect_err(|error| log::warn!("Could not create vello renderer: {error}"))
    .ok()?;
    Some(GpuShared {
        device,
        queue,
        renderer,
    })
}

/// Whether a GPU canvas device could be created on this thread. Used to
/// fall back to the CPU backend when no GPU is available.
pub(crate) fn available() -> bool {
    with_gpu(|_| {}).is_some()
}

fn with_gpu<R>(f: impl FnOnce(&mut GpuShared) -> R) -> Option<R> {
    GPU_SHARED
        .get_or_init(|| Mutex::new(create_gpu_shared()))
        .lock()
        .unwrap()
        .as_mut()
        .map(f)
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    /// Scene is drawing. It will be consumed when rendered.
    Drawing,
    /// Scene is already rendered into `pixels`; before the next draw the
    /// current pixels are put in the background by `ensure_drawing`.
    Rendered,
}

pub(crate) struct VelloGPUDrawTarget {
    scene: vello::Scene,
    /// Last rendered premultiplied RGBA8 pixels.
    pixels: Vec<u8>,
    clips: Vec<(Path, kurbo::Affine, peniko::Fill)>,
    state: State,
    size: Size2D<u32>,
    /// Cached render target texture and readback buffer for this canvas size.
    target: Option<(vello::wgpu::Texture, vello::wgpu::Buffer)>,
}

impl VelloGPUDrawTarget {
    fn push_encoded_clips(&mut self) {
        for (path, affine, fill) in &self.clips {
            self.scene.push_clip_layer(*fill, *affine, &path.0);
        }
    }

    fn ensure_drawing(&mut self) {
        if self.state == State::Rendered {
            // The scene is empty here (it is reset after every render), so the
            // previous pixels go in unclipped as the background, then the
            // recorded clips are re-applied for the new content.
            let background = peniko::ImageData {
                data: peniko::Blob::from(self.pixels.clone()),
                format: peniko::ImageFormat::Rgba8,
                alpha_type: peniko::ImageAlphaType::AlphaPremultiplied,
                width: self.size.width,
                height: self.size.height,
            };
            self.scene.draw_image(
                peniko::ImageBrush::new(background).as_ref(),
                kurbo::Affine::IDENTITY,
            );
            self.push_encoded_clips();
            self.state = State::Drawing;
        }
    }

    /// Render the accumulated scene into `pixels` if anything was drawn
    /// since the last render, then return the pixel bytes.
    fn rendered_pixels(&mut self) -> &[u8] {
        if self.state == State::Drawing {
            for _ in &self.clips {
                self.scene.pop_layer();
            }
            self.render_scene_to_pixels();
            self.scene.reset();
            self.state = State::Rendered;
        }
        &self.pixels
    }

    fn render_scene_to_pixels(&mut self) {
        use vello::wgpu;

        let width = self.size.width.max(1);
        let height = self.size.height.max(1);
        let row_bytes = width as usize * 4;
        let padded_row_bytes =
            row_bytes.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize);
        let scene = &self.scene;
        let target = &mut self.target;
        let pixels = &mut self.pixels;
        let rendered = with_gpu(|gpu| {
            let (texture, buffer) = target.get_or_insert_with(|| {
                let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("servo canvas (vello)"),
                    size: wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC,
                    view_formats: &[],
                });
                let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("servo canvas readback (vello)"),
                    size: (padded_row_bytes * height as usize) as u64,
                    usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                (texture, buffer)
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            gpu.renderer
                .render_to_texture(
                    &gpu.device,
                    &gpu.queue,
                    scene,
                    &view,
                    &vello::RenderParams {
                        base_color: peniko::Color::TRANSPARENT,
                        width,
                        height,
                        antialiasing_method: vello::AaConfig::Area,
                    },
                )
                .inspect_err(|error| log::warn!("vello render failed: {error}"))
                .ok()?;

            let mut encoder = gpu
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("servo canvas readback (vello)"),
                });
            encoder.copy_texture_to_buffer(
                texture.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(padded_row_bytes as u32),
                        rows_per_image: Some(height),
                    },
                },
                wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
            );
            gpu.queue.submit([encoder.finish()]);

            let slice = buffer.slice(..);
            let (sender, receiver) = mpsc::channel();
            slice.map_async(wgpu::MapMode::Read, move |result| {
                let _ = sender.send(result);
            });
            gpu.device
                .poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: None,
                })
                .inspect_err(|error| log::warn!("wgpu poll failed: {error}"))
                .ok()?;
            receiver
                .recv()
                .ok()?
                .inspect_err(|error| log::warn!("wgpu buffer map failed: {error}"))
                .ok()?;
            let data = slice.get_mapped_range().ok()?;
            pixels.resize(row_bytes * height as usize, 0);
            for row in 0..height as usize {
                let src = row * padded_row_bytes;
                let dst = row * row_bytes;
                pixels[dst..dst + row_bytes].copy_from_slice(&data[src..src + row_bytes]);
            }
            drop(data);
            buffer.unmap();
            Some(())
        });
        if rendered.is_none() {
            log::warn!("GPU canvas render failed; keeping previous frame");
        } else {
            // Vello's texture holds straight (unpremultiplied) alpha, but
            // canvas snapshots are premultiplied (as in the CPU backend).
            pixels::rgba8_premultiply_inplace(&mut self.pixels);
        }
    }

    fn with_composition(
        &mut self,
        composition_operation: CompositionOrBlending,
        f: impl FnOnce(&mut Self),
    ) {
        // Fast-path for default and most common composition operation
        if composition_operation == CompositionOrBlending::Composition(CompositionStyle::SourceOver)
        {
            f(self);
            return;
        }
        let canvas_rect = kurbo::Rect::from_origin_size((0., 0.), self.size.cast());
        self.scene.push_layer(
            peniko::Fill::NonZero,
            composition_operation.convert(),
            1.0,
            kurbo::Affine::IDENTITY,
            &canvas_rect,
        );
        f(self);
        self.scene.pop_layer();
    }

    fn is_viewport_cleared(&self, rect: &Rect<f32>, transform: Transform2D<f64>) -> bool {
        let transformed_rect = transform.outer_transformed_rect(&rect.cast());
        if transformed_rect.is_empty() {
            return false;
        }
        let viewport: Rect<f64> = Rect::from_size(self.get_size().cast());
        let Some(clip) = self
            .clips
            .iter()
            .try_fold(viewport, |acc, (path, affine, _)| {
                let mut bez = path.0.clone();
                bez.apply_affine(*affine);
                acc.intersection(&bez.bounding_box().into())
            })
        else {
            // clip makes no visible side effects
            return false;
        };
        transformed_rect.cast().contains_rect(&viewport) && // whole viewport is cleared
            clip.contains_rect(&viewport) // viewport is not clipped
    }
}

fn paint(style: FillOrStrokeStyle, alpha: f64) -> peniko::Brush {
    assert!((0.0..=1.0).contains(&alpha));
    let brush: peniko::Brush = style.convert();
    brush.multiply_alpha(alpha as f32)
}

/// Expands a stroke into a filled outline with kurbo's CPU stroker, for the
/// GPU backend to fill with `Fill::NonZero`.
///
/// Vello's GPU-side stroker (the `flatten` compute stage) emits the two offset
/// curves of every segment with opposite winding and connects the joins on the
/// inner side of the path without trimming them. That renders the stroke band
/// correctly only while the inner offset contour stays simple; when the line
/// width is comparable to or wider than the shape, the inner contour
/// self-intersects and its winding cancels the outer contour's, leaving a hole
/// in the middle of the shape (WPT `2d.path.rect.selfintersect`,
/// `2d.path.roundrect.selfintersect`, `2d.path.stroke.scale1` and
/// `2d.strokeStyle.parse.current.notcached`). Kurbo's stroker is the same one
/// `vello_cpu` uses (`vello_common` calls `kurbo::stroke_with`), so outlines
/// generated here match the CPU backend, which passes those tests.
///
/// Generating the outline on the CPU also applies dashing and the
/// full-precision `f64` miter limit; vello's GPU stroke style quantizes the
/// miter limit to `f16`, which cannot tell WPT `2d.line.miter.acute`'s 2.613
/// from 2.614.
///
/// Rasterization itself stays on the GPU: only outline generation (path
/// processing, not rasterization) moved to the CPU, exactly like vello's own
/// `Scene::stroke` CPU fallback and its dashed-stroke path.
fn stroked_outline(
    path: &kurbo::BezPath,
    line_options: LineOptions,
    transform: Transform2D<f64>,
) -> Option<kurbo::BezPath> {
    let stroke = line_options.convert();
    if !(stroke.width > 0.0) || !stroke.is_finite() {
        return None;
    }
    // Generate the outline in user space with a flattening tolerance scaled by
    // the transform, so that the error stays small in device pixels. The scale
    // is the largest stretch of the whole matrix: reading only its diagonal
    // would miss a rotation by 90°, whose diagonal is ~0.
    const TOLERANCE: f64 = 0.25; // `vello_common::flatten::TOL`
    let scale = transform
        .m11
        .hypot(transform.m12)
        .max(transform.m21.hypot(transform.m22))
        .max(1.0);
    let tolerance = TOLERANCE / scale;
    Some(kurbo::stroke(
        path,
        &stroke,
        &kurbo::StrokeOpts::default(),
        tolerance,
    ))
}

fn snapshot_as_image_data(mut snapshot: Snapshot) -> Arc<peniko::ImageData> {
    let size = snapshot.size().cast::<u32>();
    snapshot.transform(
        SnapshotAlphaMode::Transparent {
            premultiplied: true,
        },
        SnapshotPixelFormat::RGBA,
    );
    Arc::new(peniko::ImageData {
        data: peniko::Blob::from(Vec::from(snapshot)),
        format: peniko::ImageFormat::Rgba8,
        alpha_type: peniko::ImageAlphaType::AlphaPremultiplied,
        width: size.width,
        height: size.height,
    })
}

impl GenericDrawTarget for VelloGPUDrawTarget {
    type SourceSurface = Arc<peniko::ImageData>;

    fn new(size: Size2D<u32>) -> Self {
        Self {
            scene: vello::Scene::new(),
            pixels: vec![0; size.width as usize * size.height as usize * 4],
            clips: Vec::new(),
            state: State::Rendered,
            size,
            target: None,
        }
    }

    fn canvas_store_sizes(
        &self,
        ops: &mut malloc_size_of::MallocSizeOfOps,
    ) -> Option<Vec<CanvasStoreSizesPerType>> {
        Some(vec![CanvasStoreSizesPerType {
            name: "backing-buffer",
            size: self.pixels.size_of(ops),
            kind: ReportKind::ExplicitJemallocHeapSize,
        }])
    }

    fn clear_rect(&mut self, rect: &Rect<f32>, transform: Transform2D<f64>) {
        // The scene only ever grows, so use every opportunity to shrink it.
        if self.is_viewport_cleared(rect, transform) {
            self.scene.reset();
            self.clips.clear(); // no clips are affecting rendering
            self.state = State::Drawing;
            return;
        }
        self.ensure_drawing();
        let rect: kurbo::Rect = rect.cast().into();
        // Erasing is DestOut with an opaque source: result = backdrop * 0
        // inside the rect, untouched outside it. (An empty Compose::Clear
        // layer, as the CPU backend uses, clears the whole backdrop in
        // vello's GPU rasterizer.)
        self.scene.push_layer(
            peniko::Fill::NonZero,
            peniko::BlendMode::new(peniko::Mix::Normal, peniko::Compose::DestOut),
            1.0,
            affine(transform),
            &rect,
        );
        self.scene.fill(
            peniko::Fill::NonZero,
            affine(transform),
            peniko::Color::BLACK,
            None,
            &rect,
        );
        self.scene.pop_layer();
    }

    fn copy_surface(
        &mut self,
        surface: Self::SourceSurface,
        source: Rect<i32>,
        destination: Point2D<i32>,
    ) {
        let canvas = Rect::from_size(self.size.to_i32());
        let Some(dest) = Rect::new(destination, source.size).intersection(&canvas) else {
            return;
        };
        let source_origin = source.origin + (dest.origin - destination);
        self.rendered_pixels(); // sync pixels
        pixels::copy_rgba8_image(
            Size2D::new(surface.width, surface.height).cast(),
            Rect::new(source_origin, dest.size).to_u32(),
            surface.data.data(),
            self.size,
            dest.to_u32(),
            &mut self.pixels,
        );
    }

    fn create_similar_draw_target(&self, size: &Size2D<i32>) -> Self {
        Self::new(size.cast())
    }

    fn draw_surface(
        &mut self,
        surface: Self::SourceSurface,
        dest: Rect<f64>,
        source: Rect<f64>,
        filter: Filter,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.ensure_drawing();
        self.with_composition(composition_options.composition_operation, move |self_| {
            let brush = peniko::ImageBrush {
                image: &*surface,
                sampler: peniko::ImageSampler {
                    x_extend: peniko::Extend::Pad,
                    y_extend: peniko::Extend::Pad,
                    quality: filter.convert(),
                    alpha: composition_options.alpha as f32,
                },
            };
            let brush_transform = kurbo::Affine::translate((dest.origin.x, dest.origin.y))
                .pre_scale_non_uniform(
                    dest.size.width / source.size.width,
                    dest.size.height / source.size.height,
                );
            self_.scene.fill(
                peniko::Fill::NonZero,
                affine(transform),
                brush,
                Some(brush_transform),
                &kurbo::Rect::from_origin_size(
                    (dest.origin.x, dest.origin.y),
                    (dest.size.width, dest.size.height),
                ),
            );
        })
    }

    fn draw_surface_with_shadow(
        &self,
        _surface: Self::SourceSurface,
        _dest: &Point2D<f32>,
        _shadow_options: ShadowOptions,
        _composition_options: CompositionOptions,
    ) {
        log::warn!("no support for drawing shadows");
    }

    fn fill(
        &mut self,
        path: &Path,
        fill_rule: FillRule,
        style: FillOrStrokeStyle,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.ensure_drawing();
        let brush = paint(style, composition_options.alpha);
        self.with_composition(composition_options.composition_operation, |self_| {
            self_.scene.fill(
                fill_rule.convert(),
                affine(transform),
                &brush,
                None,
                &path.0,
            );
        });
    }

    fn fill_text(
        &mut self,
        text_runs: Vec<TextRun>,
        style: FillOrStrokeStyle,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.ensure_drawing();
        let brush = paint(style, composition_options.alpha);
        self.with_composition(composition_options.composition_operation, |self_| {
            draw_text_runs(self_, &text_runs, &brush, transform, None);
        });
    }

    fn fill_rect(
        &mut self,
        rect: &Rect<f32>,
        style: FillOrStrokeStyle,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.ensure_drawing();
        let brush = paint(style, composition_options.alpha);
        self.with_composition(composition_options.composition_operation, |self_| {
            self_.scene.fill(
                peniko::Fill::NonZero,
                affine(transform),
                &brush,
                None,
                &kurbo::Rect::from(rect.cast::<f64>()),
            );
        });
    }

    fn get_size(&self) -> Size2D<i32> {
        self.size.cast()
    }

    fn pop_clip(&mut self) {
        if self.clips.pop().is_some() && self.state == State::Drawing {
            self.scene.pop_layer();
        }
    }

    fn push_clip(&mut self, path: &Path, fill_rule: FillRule, transform: Transform2D<f64>) {
        let affine = affine(transform);
        let fill = fill_rule.convert();
        if self.state == State::Drawing {
            self.scene.push_clip_layer(fill, affine, &path.0);
        }
        self.clips.push((path.clone(), affine, fill));
    }

    fn push_clip_rect(&mut self, rect: &Rect<i32>) {
        let mut path = Path::new();
        let rect = rect.cast();
        path.rect(
            rect.origin.x,
            rect.origin.y,
            rect.size.width,
            rect.size.height,
        );
        self.push_clip(&path, FillRule::Nonzero, Transform2D::identity());
    }

    fn stroke(
        &mut self,
        path: &Path,
        style: FillOrStrokeStyle,
        line_options: LineOptions,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.ensure_drawing();
        let Some(stroked) = stroked_outline(&path.0, line_options, transform) else {
            return;
        };
        let brush = paint(style, composition_options.alpha);
        self.with_composition(composition_options.composition_operation, |self_| {
            self_.scene.fill(
                peniko::Fill::NonZero,
                affine(transform),
                &brush,
                None,
                &stroked,
            );
        });
    }

    fn stroke_text(
        &mut self,
        text_runs: Vec<TextRun>,
        style: FillOrStrokeStyle,
        line_options: LineOptions,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.ensure_drawing();
        let brush = paint(style, composition_options.alpha);
        let stroke = line_options.convert();
        self.with_composition(composition_options.composition_operation, |self_| {
            draw_text_runs(self_, &text_runs, &brush, transform, Some(&stroke));
        });
    }

    fn stroke_rect(
        &mut self,
        rect: &Rect<f32>,
        style: FillOrStrokeStyle,
        line_options: LineOptions,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.ensure_drawing();
        let rect = kurbo::Rect::from(rect.cast::<f64>()).to_path(0.1);
        let Some(stroked) = stroked_outline(&rect, line_options, transform) else {
            return;
        };
        let brush = paint(style, composition_options.alpha);
        self.with_composition(composition_options.composition_operation, |self_| {
            self_.scene.fill(
                peniko::Fill::NonZero,
                affine(transform),
                &brush,
                None,
                &stroked,
            );
        });
    }

    fn image_descriptor_and_serializable_data(
        &mut self,
    ) -> (ImageDescriptor, SerializableImageData) {
        let image_desc = ImageDescriptor {
            format: webrender_api::ImageFormat::RGBA8,
            size: self.size.cast().cast_unit(),
            stride: None,
            offset: 0,
            flags: ImageDescriptorFlags::empty(),
        };
        let data =
            SerializableImageData::Raw(GenericSharedMemory::from_bytes(self.rendered_pixels()));
        (image_desc, data)
    }

    fn snapshot(&mut self) -> Snapshot {
        Snapshot::from_vec(
            self.size.cast(),
            SnapshotPixelFormat::RGBA,
            SnapshotAlphaMode::Transparent {
                premultiplied: true,
            },
            self.rendered_pixels().to_vec(),
        )
    }

    fn surface(&mut self) -> Self::SourceSurface {
        self.rendered_pixels();
        Arc::new(peniko::ImageData {
            data: peniko::Blob::from(self.pixels.clone()),
            format: peniko::ImageFormat::Rgba8,
            alpha_type: peniko::ImageAlphaType::AlphaPremultiplied,
            width: self.size.width,
            height: self.size.height,
        })
    }

    fn create_source_surface_from_data(&self, data: Snapshot) -> Option<Self::SourceSurface> {
        Some(snapshot_as_image_data(data))
    }
}

fn affine(transform: Transform2D<f64>) -> kurbo::Affine {
    transform.cast().into()
}

fn draw_text_runs(
    target: &mut VelloGPUDrawTarget,
    text_runs: &[TextRun],
    brush: &peniko::Brush,
    transform: Transform2D<f64>,
    stroke: Option<&kurbo::Stroke>,
) {
    for text_run in text_runs {
        SHARED_FONT_CACHE.with(|font_cache| {
            let identifier = &text_run.font.identifier;
            if !font_cache.borrow().contains_key(identifier) {
                let Some(font_data_and_index) = text_run.font.font_data_and_index() else {
                    return;
                };
                let font = font_data_and_index.convert();
                font_cache.borrow_mut().insert(identifier.clone(), font);
            }

            let font_cache = font_cache.borrow();
            let Some(font) = font_cache.get(identifier) else {
                return;
            };
            let glyphs = text_run
                .glyphs_and_positions
                .iter()
                .map(|glyph_and_position| vello::Glyph {
                    id: glyph_and_position.id,
                    x: glyph_and_position.point.x,
                    y: glyph_and_position.point.y,
                });
            let draw = target
                .scene
                .draw_glyphs(font)
                .transform(affine(transform))
                .font_size(text_run.pt_size)
                .brush(brush);
            match stroke {
                Some(stroke) => draw.draw(stroke, glyphs),
                None => draw.draw(peniko::Fill::NonZero, glyphs),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use servo_canvas_traits::canvas::{LineCapStyle, LineJoinStyle};
    use style::color::AbsoluteColor;

    use super::*;
    use crate::vello_cpu_backend::VelloCPUDrawTarget;

    fn source_over() -> CompositionOptions {
        CompositionOptions {
            alpha: 1.0,
            composition_operation: CompositionOrBlending::Composition(CompositionStyle::SourceOver),
        }
    }

    fn solid(r: u8, g: u8, b: u8, a: f32) -> FillOrStrokeStyle {
        FillOrStrokeStyle::Color(AbsoluteColor::srgb_legacy(r, g, b, a))
    }

    fn snapshot_bytes<T: GenericDrawTarget>(target: &mut T) -> Vec<u8> {
        Vec::from(target.snapshot())
    }

    /// Draw the same sequence on both backends and assert the premultiplied
    /// RGBA results agree (within one step per channel, for rounding).
    fn assert_backends_agree(draw: impl Fn(&mut dyn FnMut(&Rect<f32>, FillOrStrokeStyle))) {
        let mut cpu = VelloCPUDrawTarget::new(Size2D::new(8, 8));
        let mut gpu = VelloGPUDrawTarget::new(Size2D::new(8, 8));
        draw(&mut |rect, style| {
            cpu.fill_rect(rect, style.clone(), source_over(), Transform2D::identity())
        });
        draw(&mut |rect, style| gpu.fill_rect(rect, style, source_over(), Transform2D::identity()));
        let (cpu_bytes, gpu_bytes) = (snapshot_bytes(&mut cpu), snapshot_bytes(&mut gpu));
        assert_eq!(cpu_bytes.len(), gpu_bytes.len());
        for (index, (cpu, gpu)) in cpu_bytes.iter().zip(&gpu_bytes).enumerate() {
            assert!(
                cpu.abs_diff(*gpu) <= 1,
                "byte {index}: cpu {cpu} vs gpu {gpu}\ncpu: {:?}\ngpu: {:?}",
                &cpu_bytes[..32],
                &gpu_bytes[..32]
            );
        }
    }

    #[test]
    fn gpu_matches_cpu_on_fills() {
        if !available() {
            return;
        }
        let whole = Rect::from_size(Size2D::new(8., 8.));
        let half = Rect::new(Point2D::new(0., 0.), Size2D::new(4., 8.));
        assert_backends_agree(|fill| {
            fill(&whole, solid(200, 30, 40, 1.0));
            fill(&half, solid(0, 220, 60, 0.5));
        });
        // A lone translucent fill pins down premultiplication exactly.
        assert_backends_agree(|fill| {
            fill(&whole, solid(200, 100, 50, 0.5));
        });
    }

    #[test]
    fn gpu_clear_rect_erases() {
        if !available() {
            return;
        }
        let mut gpu = VelloGPUDrawTarget::new(Size2D::new(8, 8));
        let whole = Rect::from_size(Size2D::new(8., 8.));
        gpu.fill_rect(
            &whole,
            solid(10, 20, 30, 1.0),
            source_over(),
            Transform2D::identity(),
        );
        gpu.clear_rect(
            &Rect::new(Point2D::new(0., 0.), Size2D::new(4., 8.)),
            Transform2D::identity(),
        );
        let bytes = snapshot_bytes(&mut gpu);
        assert_eq!(
            &bytes[0..4],
            &[0, 0, 0, 0],
            "cleared half is transparent: {:?}",
            &bytes[..32]
        );
        assert_eq!(
            &bytes[16..20],
            &[10, 20, 30, 255],
            "other half is kept: {:?}",
            &bytes[..32]
        );
    }

    /// A stroke much wider than the shape must cover the shape's middle on
    /// both backends. Vello's GPU-side stroker used to cancel the inner and
    /// outer winding there, leaving a hole.
    #[test]
    fn gpu_matches_cpu_on_wide_stroke_rect() {
        if !available() {
            return;
        }
        let rect = Rect::new(Point2D::new(3., 3.), Size2D::new(2., 2.));
        let mut cpu = VelloCPUDrawTarget::new(Size2D::new(8, 8));
        cpu.stroke_rect(
            &rect,
            solid(0, 255, 0, 1.0),
            LineOptions {
                width: 90.,
                cap_style: LineCapStyle::Butt,
                join_style: LineJoinStyle::Miter,
                miter_limit: 10.,
                dash: Vec::new(),
                dash_offset: 0.,
            },
            source_over(),
            Transform2D::identity(),
        );
        let mut gpu = VelloGPUDrawTarget::new(Size2D::new(8, 8));
        gpu.stroke_rect(
            &rect,
            solid(0, 255, 0, 1.0),
            LineOptions {
                width: 90.,
                cap_style: LineCapStyle::Butt,
                join_style: LineJoinStyle::Miter,
                miter_limit: 10.,
                dash: Vec::new(),
                dash_offset: 0.,
            },
            source_over(),
            Transform2D::identity(),
        );
        let cpu_bytes = snapshot_bytes(&mut cpu);
        let gpu_bytes = snapshot_bytes(&mut gpu);
        let middle = 4 * (4 * 8 + 4);
        assert_eq!(
            &cpu_bytes[middle..middle + 4],
            &[0, 255, 0, 255],
            "cpu must paint the middle of a widely stroked shape"
        );
        assert_eq!(
            &gpu_bytes[middle..middle + 4],
            &[0, 255, 0, 255],
            "gpu must paint the middle of a widely stroked shape"
        );
    }
}
