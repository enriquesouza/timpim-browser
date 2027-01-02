/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, OnceCell};
use std::cmp::min;
use std::collections::hash_map::Entry::{Occupied, Vacant};
use std::collections::{BTreeMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::{mem, thread_local};

use embedder_traits::resources::ResourceBytes;
use imsz::imsz_from_reader;
use log::{debug, error, warn};
use malloc_size_of::{MallocConditionalSizeOf, MallocSizeOf as MallocSizeOfTrait, MallocSizeOfOps};
use malloc_size_of_derive::MallocSizeOf;
use mime::Mime;
use net_traits::image_cache::{
    FontResolver, Image, ImageCache, ImageCacheFactory, ImageCacheResponseCallback,
    ImageCacheResponseMessage, ImageCacheResult, ImageLoadListener, ImageOrMetadataAvailable,
    ImageResponse, PendingImageId, RasterizationCompleteResponse, RasterizationResult, VectorImage,
};
use net_traits::request::CorsSettings;
use net_traits::{FetchResponseMsg, Metadata, NetworkError};
use paint_api::{CrossProcessPaintApi, ImageUpdate, SerializableImageData};
use parking_lot::Mutex;
use pixels::{
    CorsStatus, DecodedRasterImage, ImageCodec, ImageFrame, ImageMetadata, PixelFormat,
    RasterImage, load_from_memory,
};
use profile_traits::mem::{Report, ReportKind};
use profile_traits::path;
use resvg::tiny_skia;
use resvg::usvg::{self};
use rustc_hash::{FxHashMap, FxHashSet};
use servo_base::cross_process_instant::CrossProcessInstant;
use servo_base::id::{PipelineId, WebViewId};
use servo_base::threadpool::ThreadPool;
use servo_url::{ImmutableOrigin, ServoUrl};
use uuid::Uuid;
use webrender_api::ImageKey as WebRenderImageKey;
use webrender_api::units::DeviceIntSize;

use crate::image_cache::KeyCacheState::PipelineClosed;

const MAX_SVG_DEPTH: u32 = 500;

thread_local! {
    pub static SUPPRESS_ABORT_IN_PANIC_HOOK: Cell<bool> = const { Cell::new(false) };
}

/// Returns `true` if embedder's custom panic hook handler should *not* treat the panic
/// as a fatal error that requires termination of the engine.
///
/// This is needed to catch and silence panics in `resvg` crate. `servoshell
/// registers a custom panic hook that aborts the process in `hard_fail` mode
/// even when using `catch_unwind`.
pub fn should_panic_hook_suppress_termination() -> bool {
    SUPPRESS_ABORT_IN_PANIC_HOOK.get()
}

// We bake in rippy.png as a fallback, in case the embedder does not provide a broken
// image icon resource. This version is 229 bytes, so don't exchange it against
// something of higher resolution.
const FALLBACK_RIPPY: &[u8] = include_bytes!("resources/rippy.png");

/// The current SVG stack relies on `resvg` to provide the natural dimensions of
/// the SVG, which it automatically infers from the width/height/viewBox properties
/// of the SVG. Since these can be arbitrarily large, this can cause us to allocate
/// a pixmap with very large dimensions leading to the process being killed due to
/// memory exhaustion. For example, the `/css/css-transforms/perspective-svg-001.html`
/// test uses very large values for viewBox. Hence, we just clamp the maximum
/// width/height of the pixmap allocated for rasterization.
const MAX_SVG_PIXMAP_DIMENSION: u32 = 5000;

//
// TODO(gw): Remaining work on image cache:
//     * Make use of the prefetch support in various parts of the code.
//     * Profile time in GetImageIfAvailable - might be worth caching these
//       results per paint / layout.
//
// MAYBE(Yoric):
//     * For faster lookups, it might be useful to store the LoadKey in the
//       DOM once we have performed a first load.

// ======================================================================
// Helper functions.
// ======================================================================

fn parse_svg_document_in_memory(
    bytes: &[u8],
    usvg_options: Arc<usvg::Options>,
    font_resolver: Arc<dyn FontResolver>,
) -> Result<usvg::Tree, &'static str> {
    let image_string_href_resolver =
        Box::new(move |_: &str, _: &usvg::Options, _: &usvg::Resolvers| {
            // Do not try to load `href` in <image> as local file path.
            None
        });
    let resolvers = usvg::Resolvers {
        image_href: usvg::ImageHrefResolver {
            resolve_data: usvg::ImageHrefResolver::default_data_resolver(),
            resolve_string: image_string_href_resolver,
        },
        font: font_resolver.as_ref(),
    };

    usvg::Tree::from_data(bytes, &usvg_options, &resolvers)
        .inspect_err(|error| {
            warn!("Error when parsing SVG data: {error}");
        })
        .map_err(|_| "Not a valid SVG document")
}

fn decode_bytes_sync(
    image_decoder: &dyn ImageCodec,
    key: LoadKey,
    bytes: &[u8],
    cors: CorsStatus,
    content_type: Option<Mime>,
    usvg_options: Arc<usvg::Options>,
    font_resolver: Arc<dyn FontResolver>,
) -> DecoderMsg {
    let is_svg_document = content_type.is_some_and(|content_type| {
        (
            content_type.type_(),
            content_type.subtype(),
            content_type.suffix(),
        ) == (mime::IMAGE, mime::SVG, Some(mime::XML))
    });

    let image = if is_svg_document {
        parse_svg_document_in_memory(bytes, usvg_options, font_resolver)
            .ok()
            .map(|svg_tree| {
                RasterOrVectorImage::Vector(VectorImageData {
                    svg_tree: Arc::new(svg_tree),
                    cors_status: cors,
                    source_byte_size: (bytes.len() as u64).max(4096),
                })
            })
    } else {
        load_from_memory(image_decoder, bytes, cors).map(RasterOrVectorImage::Raster)
    };

    DecoderMsg { key, image }
}

fn set_webrender_image_key(
    paint_api: &CrossProcessPaintApi,
    image: &mut RasterImage,
    image_key: WebRenderImageKey,
) {
    if image.id.is_some() {
        return;
    }

    let (descriptor, ipc_shared_memory, should_be_cached) =
        image.webrender_image_descriptor_and_data_for_frame(0);
    let data = SerializableImageData::Raw(ipc_shared_memory);

    paint_api.add_image(image_key, descriptor, data, should_be_cached);
    image.id = Some(image_key);
}

// ======================================================================
// Aux structs and enums.
// ======================================================================

/// <https://html.spec.whatwg.org/multipage/#list-of-available-images>
type ImageKey = (ServoUrl, ImmutableOrigin, Option<CorsSettings>);

// Represents all the currently pending loads/decodings. For
// performance reasons, loads are indexed by a dedicated load key.
#[derive(Default, MallocSizeOf)]
struct AllPendingLoads {
    // The loads, indexed by a load key. Used during most operations,
    // for performance reasons.
    loads: FxHashMap<LoadKey, PendingLoad>,

    // Get a load key from its url and requesting origin. Used ony when starting and
    // finishing a load or when adding a new listener.
    url_to_load_key: FxHashMap<ImageKey, LoadKey>,

    // A counter used to generate instances of LoadKey
    keygen: LoadKeyGenerator,
}

impl AllPendingLoads {
    fn new() -> AllPendingLoads {
        AllPendingLoads {
            loads: FxHashMap::default(),
            url_to_load_key: FxHashMap::default(),
            keygen: LoadKeyGenerator::new(),
        }
    }

    // get a PendingLoad from its LoadKey.
    fn get_by_key_mut(&mut self, key: &LoadKey) -> Option<&mut PendingLoad> {
        self.loads.get_mut(key)
    }

    fn remove(&mut self, key: &LoadKey) -> Option<PendingLoad> {
        self.loads.remove(key).inspect(|pending_load| {
            self.url_to_load_key
                .remove(&(
                    pending_load.url.clone(),
                    pending_load.load_origin.clone(),
                    pending_load.cors_setting,
                ))
                .unwrap();
        })
    }

    fn get_cached(
        &mut self,
        url: ServoUrl,
        origin: &ImmutableOrigin,
        cors_status: Option<CorsSettings>,
    ) -> CacheResult<'_> {
        match self
            .url_to_load_key
            .entry((url.clone(), origin.clone(), cors_status))
        {
            Occupied(url_entry) => {
                let load_key = url_entry.get();
                CacheResult::Hit(*load_key, self.loads.get_mut(load_key).unwrap())
            },
            Vacant(url_entry) => {
                let load_key = self.keygen.next();
                url_entry.insert(load_key);

                let pending_load = PendingLoad::new(url, origin.clone(), cors_status);
                match self.loads.entry(load_key) {
                    Occupied(_) => unreachable!(),
                    Vacant(load_entry) => {
                        let mut_load = load_entry.insert(pending_load);
                        CacheResult::Miss(Some((load_key, mut_load)))
                    },
                }
            },
        }
    }
}

/// Result of accessing a cache.
enum CacheResult<'a> {
    /// The value was in the cache.
    Hit(LoadKey, &'a mut PendingLoad),
    /// The value was not in the cache and needed to be regenerated.
    Miss(Option<(LoadKey, &'a mut PendingLoad)>),
}

/// Represents an image that has completed loading.
/// Images that fail to load (due to network or decode
/// failure) are still stored here, so that they aren't
/// fetched again.
#[derive(MallocSizeOf)]
struct CompletedLoad {
    image_response: ImageResponse,
    id: PendingImageId,
    /// Decoded byte size charged against `network_image_cache_max_bytes`.
    byte_size: u64,
    lru_seq: u64,
}

impl CompletedLoad {
    fn new(image_response: ImageResponse, id: PendingImageId, lru_seq: u64) -> CompletedLoad {
        let byte_size = match &image_response {
            ImageResponse::Loaded(Image::Raster(image), _) => image.bytes.len() as u64,
            _ => 0,
        };
        CompletedLoad {
            image_response,
            id,
            byte_size,
            lru_seq,
        }
    }
}

#[derive(Clone, MallocSizeOf)]
struct VectorImageData {
    #[conditional_malloc_size_of]
    svg_tree: Arc<usvg::Tree>,
    cors_status: CorsStatus,
    source_byte_size: u64,
}

#[derive(Clone, MallocSizeOf)]
struct VectorEntry {
    data: VectorImageData,
    byte_size: u64,
    lru_seq: u64,
}

impl std::fmt::Debug for VectorImageData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VectorImageData").finish()
    }
}

enum RasterOrVectorImage {
    Raster(RasterImage),
    Vector(VectorImageData),
}

/// Message that the decoder worker threads send to the image cache.
struct DecoderMsg {
    key: LoadKey,
    image: Option<RasterOrVectorImage>,
}

#[derive(MallocSizeOf)]
enum ImageBytes {
    InProgress(Vec<u8>),
    Complete(#[conditional_malloc_size_of] Arc<Vec<u8>>),
}

impl ImageBytes {
    fn extend_from_slice(&mut self, data: &[u8]) {
        match *self {
            ImageBytes::InProgress(ref mut bytes) => bytes.extend_from_slice(data),
            ImageBytes::Complete(_) => panic!("attempted modification of complete image bytes"),
        }
    }

    fn mark_complete(&mut self) -> Arc<Vec<u8>> {
        let mut bytes = {
            let own_bytes = match *self {
                ImageBytes::InProgress(ref mut bytes) => bytes,
                ImageBytes::Complete(_) => panic!("attempted modification of complete image bytes"),
            };
            mem::take(own_bytes)
        };
        bytes.shrink_to_fit();
        let bytes = Arc::new(bytes);
        *self = ImageBytes::Complete(bytes.clone());
        bytes
    }

    fn as_slice(&self) -> &[u8] {
        match *self {
            ImageBytes::InProgress(ref bytes) => bytes,
            ImageBytes::Complete(ref bytes) => bytes,
        }
    }

    fn set_capacity(&mut self, size: usize) {
        match self {
            ImageBytes::InProgress(items) => items.reserve(size.saturating_sub(items.len())),
            ImageBytes::Complete(_) => error!("Want to set capacity on already completed image."),
        }
    }
}

// A key used to communicate during loading.
type LoadKey = PendingImageId;

#[derive(Default, MallocSizeOf)]
struct LoadKeyGenerator {
    counter: u64,
}

impl LoadKeyGenerator {
    fn new() -> LoadKeyGenerator {
        LoadKeyGenerator { counter: 0 }
    }
    fn next(&mut self) -> PendingImageId {
        self.counter += 1;
        PendingImageId(self.counter)
    }
}

#[derive(Debug)]
enum LoadResult {
    LoadedRasterImage(RasterImage),
    LoadedVectorImage(VectorImageData),
    FailedToLoadOrDecode,
}

/// Represents an image that is either being loaded
/// by the resource thread, or decoded by a worker thread.
#[derive(MallocSizeOf)]
struct PendingLoad {
    /// The bytes loaded so far. Reset to an empty vector once loading
    /// is complete and the buffer has been transmitted to the decoder.
    bytes: ImageBytes,

    /// Image metadata, if available.
    metadata: Option<ImageMetadata>,

    /// Once loading is complete, the result of the operation.
    result: Option<Result<(), NetworkError>>,

    /// The time when the response finished loading.
    response_end: Option<CrossProcessInstant>,

    /// The listeners that are waiting for this response to complete.
    listeners: Vec<ImageLoadListener>,

    /// The url being loaded. Do not forget that this may be several Mb
    /// if we are loading a data: url.
    url: ServoUrl,

    /// The origin that requested this load.
    load_origin: ImmutableOrigin,

    /// The CORS attribute setting for the requesting
    cors_setting: Option<CorsSettings>,

    /// The CORS status of this image response.
    cors_status: CorsStatus,

    /// The URL of the final response that contains a body.
    final_url: Option<ServoUrl>,

    /// The MIME type from the `Content-type` header of the HTTP response, if any.
    content_type: Option<Mime>,
}

impl PendingLoad {
    fn new(
        url: ServoUrl,
        load_origin: ImmutableOrigin,
        cors_setting: Option<CorsSettings>,
    ) -> PendingLoad {
        PendingLoad {
            bytes: ImageBytes::InProgress(vec![]),
            metadata: None,
            result: None,
            response_end: None,
            listeners: vec![],
            url,
            load_origin,
            final_url: None,
            cors_setting,
            cors_status: CorsStatus::Unsafe,
            content_type: None,
        }
    }

    fn add_listener(&mut self, listener: ImageLoadListener) {
        self.listeners.push(listener);
    }
}

#[derive(Default, MallocSizeOf)]
struct RasterizationTask {
    #[ignore_malloc_size_of = "Fn is difficult to measure"]
    listeners: Vec<(PipelineId, ImageCacheResponseCallback)>,
    result: Option<RasterImage>,
    byte_size: u64,
    lru_seq: u64,
}

/// Used for storing images that do not have a `WebRenderImageKey` yet.
#[derive(Debug, MallocSizeOf)]
enum PendingKey {
    RasterImage((LoadKey, RasterImage)),
    Svg((LoadKey, RasterImage, DeviceIntSize)),
}

/// The state of the `WebRenderImageKey`` cache
#[derive(Debug, Default, MallocSizeOf)]
enum KeyCacheState {
    /// We already requested a batch of keys.
    PendingBatch,
    /// We have some keys in the cache.
    Ready(Vec<WebRenderImageKey>),
    /// Currently filling images from the KeyCache. No new keys will be requested.
    Processing,
    /// We will not process any images anymore because the pipeline is shut down.
    #[default]
    PipelineClosed,
}

impl KeyCacheState {
    fn size(&self) -> usize {
        match self {
            KeyCacheState::PendingBatch |
            KeyCacheState::Processing |
            KeyCacheState::PipelineClosed => 0,
            KeyCacheState::Ready(items) => items.len(),
        }
    }
}

/// As getting new keys takes a round trip over the constellation, we keep a small cache of them.
/// Additionally, this cache will store image resources that do not have a key yet because those
/// are needed to complete the load.
#[derive(Default, MallocSizeOf)]
struct KeyCache {
    /// A cache of `WebRenderImageKey`.
    cache: KeyCacheState,
    /// These images are loaded but have no key assigned to yet.
    images_pending_keys: VecDeque<PendingKey>,
    /// A set of `LoadKey` and image size pairs which have been evicted
    /// but are either being rasterized or are in images_pending_key
    evicted_images: FxHashSet<(LoadKey, DeviceIntSize)>,
}

impl KeyCache {
    fn new() -> Self {
        KeyCache {
            cache: KeyCacheState::Ready(Vec::new()),
            images_pending_keys: VecDeque::new(),
            evicted_images: FxHashSet::default(),
        }
    }
}

#[derive(Debug, Default, MallocSizeOf)]
/// A structure that stores if a current SVG element with a PendingImageId and a DeviceIntSize is already being rasterized.
struct SvgRasterizationTaskStore(FxHashSet<(PendingImageId, DeviceIntSize)>);

impl SvgRasterizationTaskStore {
    /// Returns true if it is already being rasterized, otherwise false and sets it.
    fn is_or_set_being_rasterized(
        &mut self,
        pending_image_id: PendingImageId,
        size: DeviceIntSize,
    ) -> bool {
        !self.0.insert((pending_image_id, size))
    }

    /// Removes the task
    fn remove_being_rasterized(&mut self, pending_image_id: PendingImageId, size: DeviceIntSize) {
        self.0.remove(&(pending_image_id, size));
    }

    fn remove_all_for_id(&mut self, pending_image_id: PendingImageId) {
        self.0.retain(|(id, _size)| *id != pending_image_id);
    }

    #[inline]
    fn has_tasks_for_id(&self, pending_image_id: PendingImageId) -> bool {
        self.0.iter().any(|(id, _size)| *id == pending_image_id)
    }
}

type ImageUpdateList = smallvec::SmallVec<[ImageUpdate; 1]>;

#[derive(Clone, Debug, MallocSizeOf)]
enum EvictableEntry {
    Completed(ImageKey),
    Vector(PendingImageId),
    RasterizedSvg(PendingImageId, DeviceIntSize),
}

/// ## Image cache implementation.
#[derive(MallocSizeOf)]
struct ImageCacheStore {
    /// Images that are loading over network, or decoding.
    pending_loads: AllPendingLoads,

    /// Images that have finished loading (successful or not)
    completed_loads: FxHashMap<ImageKey, CompletedLoad>,

    /// O(1) index from `PendingImageId` to `ImageKey` inside `completed_loads`.
    completed_load_id_to_key: FxHashMap<PendingImageId, ImageKey>,

    /// Unified LRU queue across raster loads, vector trees, and rasterized SVG pixmaps.
    lru_queue: BTreeMap<u64, EvictableEntry>,
    next_lru_seq: u64,

    /// Sum of decoded raster + SVG vector/pixmap bytes charged against `network_image_cache_max_bytes`.
    cached_bytes: u64,

    /// Vector (e.g. SVG) images that have been sucessfully loaded and parsed
    /// but are yet to be rasterized. Since the same SVG data can be used for
    /// rasterizing at different sizes, we use this hashmap to share the data.
    vector_images: FxHashMap<PendingImageId, VectorEntry>,

    /// Vector images for which rasterization at a particular size has started
    /// or completed. If completed, the `result` member of `RasterizationTask`
    /// contains the rasterized image.
    rasterized_vector_images: FxHashMap<(PendingImageId, DeviceIntSize), RasterizationTask>,

    /// Maps a pending image id to a set of sizes for which that image was requested
    svg_rasterization_task_store: SvgRasterizationTaskStore,

    /// The [`RasterImage`] used for the broken image icon, initialized lazily, only when necessary.
    #[conditional_malloc_size_of]
    broken_image_icon_image: OnceCell<Option<Arc<RasterImage>>>,

    /// Cross-process `Paint` API instance.
    paint_api: CrossProcessPaintApi,

    /// The [`WebView`] of the `Webview` associated with this [`ImageCache`].
    webview_id: WebViewId,

    /// The [`PipelineId`] of the `Pipeline` associated with this [`ImageCache`].
    pipeline_id: PipelineId,

    /// Main struct to handle the cache of `WebRenderImageKey` and
    /// images that do not have a key yet.
    key_cache: KeyCache,
}

impl ImageCacheStore {
    #[cfg(feature = "test-util")]
    fn number_of_rasterize_tasks(&self) -> usize {
        self.svg_rasterization_task_store.0.len()
    }

    /// Finishes loading the image by setting the WebRenderImageKey and calling `compete_load` or `complete_load_svg`.
    fn set_key_and_finish_load(&mut self, pending_image: PendingKey, image_key: WebRenderImageKey) {
        match pending_image {
            PendingKey::RasterImage((pending_id, mut raster_image)) => {
                // We can have concurrent sync and async loads for the same image, so if it's
                // not pending anymore we early return since the async result will be ignored in that case.
                if self.pending_loads.get_by_key_mut(&pending_id).is_none() {
                    return;
                }
                set_webrender_image_key(&self.paint_api, &mut raster_image, image_key);
                self.complete_load(pending_id, LoadResult::LoadedRasterImage(raster_image));
            },
            PendingKey::Svg((pending_id, mut raster_image, requested_size)) => {
                // We can have concurrent sync and async loads for the same image, so if it's
                // not pending anymore we early return since the async result will be ignored in that case.
                if !self
                    .rasterized_vector_images
                    .contains_key(&(pending_id, requested_size))
                {
                    return;
                }
                set_webrender_image_key(&self.paint_api, &mut raster_image, image_key);
                self.svg_rasterization_task_store
                    .remove_being_rasterized(pending_id, requested_size);
                self.complete_load_svg(raster_image, pending_id, requested_size);
            },
        }
    }

    /// If a key is available the image will be immediately loaded, otherwise it will load then the next batch of
    /// keys is received. Only call this if the image does not have a `LoadKey` yet.
    fn load_image_with_keycache(&mut self, pending_image: PendingKey) {
        if let PendingKey::Svg((pending_id, ref _raster_image, requested_size)) = pending_image &&
            self.key_cache
                .evicted_images
                .remove(&(pending_id, requested_size))
        {
            self.svg_rasterization_task_store
                .remove_being_rasterized(pending_id, requested_size);
            return;
        }
        match self.key_cache.cache {
            KeyCacheState::PendingBatch | KeyCacheState::Processing => {
                self.key_cache.images_pending_keys.push_back(pending_image);
            },
            KeyCacheState::Ready(ref mut cache) => match cache.pop() {
                Some(image_key) => {
                    self.set_key_and_finish_load(pending_image, image_key);
                },
                None => {
                    self.key_cache.images_pending_keys.push_back(pending_image);
                    self.fetch_more_image_keys();
                },
            },
            KeyCacheState::PipelineClosed => {},
        }
    }

    fn evict_image_from_keycache(
        &mut self,
        image_id: &PendingImageId,
        requested_size: &DeviceIntSize,
    ) {
        self.key_cache
            .evicted_images
            .insert((*image_id, *requested_size));
    }

    fn fetch_more_image_keys(&mut self) {
        self.key_cache.cache = KeyCacheState::PendingBatch;
        self.paint_api
            .generate_image_key_async(self.webview_id, self.pipeline_id);
    }

    /// Insert received keys into the cache and complete the loading of images.
    fn insert_keys_and_load_images(&mut self, image_keys: Vec<WebRenderImageKey>) {
        match &mut self.key_cache.cache {
            KeyCacheState::Processing => {
                // We can set this now to ready as we have the exclusive write access.
                self.key_cache.cache = KeyCacheState::Ready(image_keys);
                let len = min(
                    self.key_cache.cache.size(),
                    self.key_cache.images_pending_keys.len(),
                );
                let images = self
                    .key_cache
                    .images_pending_keys
                    .drain(0..len)
                    .collect::<Vec<PendingKey>>();
                for key in images {
                    self.load_image_with_keycache(key);
                }
                // It is important to fetch new image keys as we might have missed previous returns.
                if !self.key_cache.images_pending_keys.is_empty() {
                    self.paint_api
                        .generate_image_key_async(self.webview_id, self.pipeline_id);
                    self.key_cache.cache = KeyCacheState::PendingBatch
                }
            },
            KeyCacheState::PendingBatch | KeyCacheState::Ready(_) => {
                unreachable!("A batch was received while we didn't request one")
            },
            PipelineClosed => {},
        }
    }

    fn next_lru_seq(&mut self) -> u64 {
        let seq = self.next_lru_seq;
        self.next_lru_seq = self.next_lru_seq.saturating_add(1);
        seq
    }

    fn touch_completed_load(&mut self, key: &ImageKey) {
        let new_seq = self.next_lru_seq();
        if let Some(load) = self.completed_loads.get_mut(key) {
            let old_seq = load.lru_seq;
            load.lru_seq = new_seq;
            if let Some(entry) = self.lru_queue.remove(&old_seq) {
                self.lru_queue.insert(new_seq, entry);
            }
        }
    }

    fn touch_vector_image(&mut self, image_id: PendingImageId) {
        let new_seq = self.next_lru_seq();
        if let Some(entry) = self.vector_images.get_mut(&image_id) {
            let old_seq = entry.lru_seq;
            entry.lru_seq = new_seq;
            if let Some(item) = self.lru_queue.remove(&old_seq) {
                self.lru_queue.insert(new_seq, item);
            }
        }
    }

    fn touch_rasterized_svg(&mut self, image_id: PendingImageId, requested_size: DeviceIntSize) {
        let new_seq = self.next_lru_seq();
        if let Some(task) = self
            .rasterized_vector_images
            .get_mut(&(image_id, requested_size))
        {
            let old_seq = task.lru_seq;
            task.lru_seq = new_seq;
            if let Some(item) = self.lru_queue.remove(&old_seq) {
                self.lru_queue.insert(new_seq, item);
            }
        }
    }

    /// Complete the loading the of the rasterized svg image. This needs the `RasterImage` to
    /// already have a `WebRenderImageKey`.
    fn complete_load_svg(
        &mut self,
        rasterized_image: RasterImage,
        pending_image_id: PendingImageId,
        requested_size: DeviceIntSize,
    ) {
        let byte_size = (rasterized_image.metadata.width as u64)
            .saturating_mul(rasterized_image.metadata.height as u64)
            .saturating_mul(4)
            .max(rasterized_image.bytes.len() as u64);
        let new_seq = self.next_lru_seq();
        let listeners = {
            if let Some(task) = self
                .rasterized_vector_images
                .get_mut(&(pending_image_id, requested_size))
            {
                self.cached_bytes = self.cached_bytes.saturating_sub(task.byte_size);
                if task.byte_size > 0 || task.result.is_some() {
                    self.lru_queue.remove(&task.lru_seq);
                }
                task.byte_size = byte_size;
                task.lru_seq = new_seq;
                task.result = Some(rasterized_image);
                self.cached_bytes = self.cached_bytes.saturating_add(byte_size);
                self.lru_queue.insert(
                    new_seq,
                    EvictableEntry::RasterizedSvg(pending_image_id, requested_size),
                );
                std::mem::take(&mut task.listeners)
            } else {
                Vec::new()
            }
        };

        self.evict_over_budget(None, Some((pending_image_id, requested_size)));

        for (pipeline_id, callback) in listeners {
            callback(ImageCacheResponseMessage::VectorImageRasterizationComplete(
                RasterizationCompleteResponse {
                    pipeline_id,
                    image_id: pending_image_id,
                    requested_size,
                },
            ));
        }
    }

    /// The rest of complete load. This requires that images have a valid `WebRenderImageKey`.
    fn complete_load(&mut self, key: LoadKey, load_result: LoadResult) {
        debug!("Completed decoding for {:?}", load_result);
        let pending_load = match self.pending_loads.remove(&key) {
            Some(load) => load,
            None => return,
        };
        let url = pending_load.final_url;
        let image_response = match load_result {
            LoadResult::LoadedRasterImage(mut raster_image) => {
                assert!(raster_image.id.is_some());
                raster_image.load_time = pending_load.response_end;
                ImageResponse::Loaded(Image::Raster(Arc::new(raster_image)), url.unwrap())
            },
            LoadResult::LoadedVectorImage(vector_image) => {
                let vec_seq = self.next_lru_seq();
                let vec_byte_size = vector_image.source_byte_size;
                if let Some(old_vec) = self.vector_images.insert(
                    key,
                    VectorEntry {
                        data: vector_image.clone(),
                        byte_size: vec_byte_size,
                        lru_seq: vec_seq,
                    },
                ) {
                    self.cached_bytes = self.cached_bytes.saturating_sub(old_vec.byte_size);
                    self.lru_queue.remove(&old_vec.lru_seq);
                }
                self.cached_bytes = self.cached_bytes.saturating_add(vec_byte_size);
                self.lru_queue.insert(vec_seq, EvictableEntry::Vector(key));

                let natural_dimensions = vector_image.svg_tree.size().to_int_size();
                let metadata = ImageMetadata {
                    width: natural_dimensions.width(),
                    height: natural_dimensions.height(),
                };

                let vector_image = VectorImage {
                    id: key,
                    svg_id: None,
                    metadata,
                    cors_status: vector_image.cors_status,
                    load_time: pending_load.response_end,
                };
                ImageResponse::Loaded(Image::Vector(vector_image), url.unwrap())
            },
            LoadResult::FailedToLoadOrDecode => ImageResponse::FailedToLoadOrDecode,
        };

        let seq = self.next_lru_seq();
        let completed_load = CompletedLoad::new(image_response.clone(), key, seq);
        self.insert_completed_load(
            (
                pending_load.url,
                pending_load.load_origin,
                pending_load.cors_setting,
            ),
            completed_load,
        );

        for listener in pending_load.listeners {
            listener.respond(image_response.clone());
        }
    }

    fn insert_completed_load(&mut self, key: ImageKey, completed_load: CompletedLoad) {
        self.cached_bytes = self.cached_bytes.saturating_add(completed_load.byte_size);
        let new_seq = completed_load.lru_seq;
        let new_id = completed_load.id;
        if let Some(replaced) = self.completed_loads.insert(key.clone(), completed_load) {
            self.cached_bytes = self.cached_bytes.saturating_sub(replaced.byte_size);
            self.completed_load_id_to_key.remove(&replaced.id);
            self.lru_queue.remove(&replaced.lru_seq);
        }
        self.completed_load_id_to_key.insert(new_id, key.clone());
        self.lru_queue
            .insert(new_seq, EvictableEntry::Completed(key.clone()));
        self.evict_over_budget(Some(&key), None);
    }

    fn remove_vector_entry_only(&mut self, image_id: PendingImageId) {
        if let Some(old_vec) = self.vector_images.remove(&image_id) {
            self.cached_bytes = self.cached_bytes.saturating_sub(old_vec.byte_size);
            self.lru_queue.remove(&old_vec.lru_seq);
        }
    }

    fn remove_completed_load_by_id(
        &mut self,
        image_id: PendingImageId,
        deletions: &mut ImageUpdateList,
    ) {
        if let Some(key) = self.completed_load_id_to_key.remove(&image_id) &&
            let Some(evicted) = self.completed_loads.remove(&key)
        {
            self.cached_bytes = self.cached_bytes.saturating_sub(evicted.byte_size);
            self.lru_queue.remove(&evicted.lru_seq);
            if let ImageResponse::Loaded(Image::Raster(image), _) = evicted.image_response &&
                let Some(wr_id) = image.id
            {
                deletions.push(ImageUpdate::DeleteImage(wr_id));
            }
        }
    }

    fn remove_all_for_vector_id(&mut self, image_id: PendingImageId) {
        let mut deletions = ImageUpdateList::new();
        self.svg_rasterization_task_store
            .remove_all_for_id(image_id);
        let sizes_to_remove: Vec<DeviceIntSize> = self
            .rasterized_vector_images
            .keys()
            .filter_map(|&(id, size)| (id == image_id).then_some(size))
            .collect();
        for size in sizes_to_remove {
            self.remove_rasterized_vector_image_batched(&image_id, &size, &mut deletions);
        }
        self.remove_vector_entry_only(image_id);
        self.remove_completed_load_by_id(image_id, &mut deletions);
        if !deletions.is_empty() {
            self.paint_api
                .update_images(self.webview_id.into(), deletions);
        }
    }

    #[cold]
    fn cleanup_failed_rasterization(
        &mut self,
        image_id: PendingImageId,
        requested_size: DeviceIntSize,
    ) {
        self.svg_rasterization_task_store
            .remove_being_rasterized(image_id, requested_size);
        if let Some(task) = self
            .rasterized_vector_images
            .remove(&(image_id, requested_size))
        {
            self.cached_bytes = self.cached_bytes.saturating_sub(task.byte_size);
            if task.byte_size > 0 || task.result.is_some() {
                self.lru_queue.remove(&task.lru_seq);
            }
        }
        self.remove_vector_entry_only(image_id);
        let mut deletions = smallvec::SmallVec::new();
        self.remove_completed_load_by_id(image_id, &mut deletions);
        if !deletions.is_empty() {
            self.paint_api
                .update_images(self.webview_id.into(), deletions);
        }
    }

    fn evict_over_budget(
        &mut self,
        keep_completed: Option<&ImageKey>,
        keep_svg: Option<(PendingImageId, DeviceIntSize)>,
    ) {
        let max_bytes = servo_config::pref!(network_image_cache_max_bytes);
        if max_bytes == 0 || self.cached_bytes <= max_bytes {
            return;
        }
        let mut deletions = ImageUpdateList::new();
        let mut skipped: Vec<(u64, EvictableEntry)> = Vec::new();
        while self.cached_bytes > max_bytes {
            let Some((seq, item)) = self.lru_queue.pop_first() else {
                break;
            };
            match &item {
                EvictableEntry::Completed(key) => {
                    if keep_completed == Some(key) {
                        skipped.push((seq, item));
                        continue;
                    }
                    if let Some(load) = self.completed_loads.get(key) &&
                        matches!(
                            load.image_response,
                            ImageResponse::Loaded(Image::Vector(_), _)
                        ) &&
                        (keep_svg.is_some_and(|(keep_id, _)| keep_id == load.id) ||
                            self.svg_rasterization_task_store.has_tasks_for_id(load.id) ||
                            self.rasterized_vector_images
                                .keys()
                                .any(|(id, _)| *id == load.id))
                    {
                        skipped.push((seq, item));
                        continue;
                    }
                    if let Some(evicted) = self.completed_loads.remove(key) {
                        self.completed_load_id_to_key.remove(&evicted.id);
                        self.cached_bytes = self.cached_bytes.saturating_sub(evicted.byte_size);
                        match evicted.image_response {
                            ImageResponse::Loaded(Image::Raster(image), _) => {
                                if let Some(id) = image.id {
                                    deletions.push(ImageUpdate::DeleteImage(id));
                                }
                            },
                            ImageResponse::Loaded(Image::Vector(vec_img), _) => {
                                self.remove_vector_entry_only(vec_img.id);
                            },
                            _ => {},
                        }
                    }
                },
                EvictableEntry::Vector(image_id) => {
                    let image_id = *image_id;
                    if keep_svg.is_some_and(|(keep_id, _)| keep_id == image_id) ||
                        keep_completed.is_some_and(|k| {
                            self.completed_loads
                                .get(k)
                                .is_some_and(|l| l.id == image_id)
                        }) ||
                        self.svg_rasterization_task_store.has_tasks_for_id(image_id) ||
                        self.rasterized_vector_images
                            .keys()
                            .any(|(id, _)| *id == image_id)
                    {
                        skipped.push((seq, item));
                        continue;
                    }
                    self.remove_vector_entry_only(image_id);
                    self.remove_completed_load_by_id(image_id, &mut deletions);
                },
                EvictableEntry::RasterizedSvg(image_id, size) => {
                    let key = (*image_id, *size);
                    if keep_svg == Some(key) {
                        skipped.push((seq, item));
                        continue;
                    }
                    if let Some(entry) = self.rasterized_vector_images.remove(&key) {
                        self.cached_bytes = self.cached_bytes.saturating_sub(entry.byte_size);
                        if let Some(result) = entry.result {
                            if let Some(id) = result.id {
                                deletions.push(ImageUpdate::DeleteImage(id));
                            }
                        } else {
                            self.evict_image_from_keycache(image_id, size);
                        }
                    }
                },
            }
        }
        for (seq, item) in skipped {
            self.lru_queue.insert(seq, item);
        }
        if !deletions.is_empty() {
            self.paint_api
                .update_images(self.webview_id.into(), deletions);
        }
    }

    fn remove_loaded_image(
        &mut self,
        url: &ServoUrl,
        origin: &ImmutableOrigin,
        cors_setting: &Option<CorsSettings>,
    ) {
        let removed_key = (url.clone(), origin.clone(), *cors_setting);
        let removed = self.completed_loads.remove(&removed_key);
        if let Some(removed) = &removed {
            self.cached_bytes = self.cached_bytes.saturating_sub(removed.byte_size);
            self.completed_load_id_to_key.remove(&removed.id);
            self.lru_queue.remove(&removed.lru_seq);
        }
        if let Some(loaded_image) = removed &&
            let ImageResponse::Loaded(Image::Raster(image), _) = loaded_image.image_response &&
            let Some(id) = image.id
        {
            self.paint_api.update_images(
                self.webview_id.into(),
                vec![ImageUpdate::DeleteImage(id)].into(),
            );
        }
    }

    fn remove_rasterized_vector_image_batched(
        &mut self,
        image_id: &PendingImageId,
        device_size: &DeviceIntSize,
        deletions: &mut ImageUpdateList,
    ) {
        if let Some(entry) = self
            .rasterized_vector_images
            .remove(&(*image_id, *device_size))
        {
            self.cached_bytes = self.cached_bytes.saturating_sub(entry.byte_size);
            if entry.byte_size > 0 || entry.result.is_some() {
                self.lru_queue.remove(&entry.lru_seq);
            }
            if let Some(result) = entry.result {
                if let Some(image_id) = result.id {
                    deletions.push(ImageUpdate::DeleteImage(image_id));
                }
            } else {
                self.evict_image_from_keycache(image_id, device_size);
            }
        } else {
            self.evict_image_from_keycache(image_id, device_size);
        }
    }

    /// Return a completed image if it exists, or None if there is no complete load
    /// or the complete load is not fully decoded or is unavailable.
    fn get_completed_image_if_available(
        &self,
        url: ServoUrl,
        origin: ImmutableOrigin,
        cors_setting: Option<CorsSettings>,
    ) -> Option<Result<(Image, ServoUrl), ()>> {
        self.completed_loads
            .get(&(url, origin, cors_setting))
            .map(|completed_load| match &completed_load.image_response {
                ImageResponse::Loaded(image, url) => Ok((image.clone(), url.clone())),
                ImageResponse::FailedToLoadOrDecode | ImageResponse::MetadataLoaded(_) => Err(()),
            })
    }

    /// Handle a message from one of the decoder worker threads or from a sync
    /// decoding operation.
    fn handle_decoder(&mut self, msg: DecoderMsg) {
        let image = match msg.image {
            None => LoadResult::FailedToLoadOrDecode,
            Some(RasterOrVectorImage::Raster(raster_image)) => {
                self.load_image_with_keycache(PendingKey::RasterImage((msg.key, raster_image)));
                return;
            },
            Some(RasterOrVectorImage::Vector(vector_image_data)) => {
                LoadResult::LoadedVectorImage(vector_image_data)
            },
        };
        self.complete_load(msg.key, image);
    }
}

pub struct ImageCacheFactoryImpl {
    /// The data to use for the broken image icon used when images cannot load.
    broken_image_icon_data: Arc<ResourceBytes>,
    /// Thread pool for image decoding
    thread_pool: Arc<ThreadPool>,
    /// The image codec to use for image caches created with this factory.
    image_decoder: Arc<dyn ImageCodec>,
    /// Shared `usvg::Options` reused across all pipelines created by this factory.
    usvg_options: Arc<usvg::Options>,
}

impl ImageCacheFactoryImpl {
    pub fn new(image_decoder: Arc<dyn ImageCodec>, broken_image_icon_data: ResourceBytes) -> Self {
        debug!("Creating new ImageCacheFactoryImpl");

        let opt = usvg::Options {
            max_depth: MAX_SVG_DEPTH,
            ..usvg::Options::default()
        };

        Self {
            broken_image_icon_data: Arc::new(broken_image_icon_data),
            thread_pool: ThreadPool::global(),
            image_decoder,
            usvg_options: Arc::new(opt),
        }
    }

    pub fn codec(&self) -> Arc<dyn ImageCodec> {
        self.image_decoder.clone()
    }
}

impl ImageCacheFactory for ImageCacheFactoryImpl {
    fn create(
        &self,
        webview_id: WebViewId,
        pipeline_id: PipelineId,
        paint_api: &CrossProcessPaintApi,
        font_resolver: Arc<dyn FontResolver>,
    ) -> Arc<dyn ImageCache> {
        Arc::new(ImageCacheImpl {
            store: Arc::new(Mutex::new(ImageCacheStore {
                pending_loads: AllPendingLoads::new(),
                completed_loads: FxHashMap::default(),
                completed_load_id_to_key: FxHashMap::default(),
                lru_queue: BTreeMap::new(),
                next_lru_seq: 0,
                cached_bytes: 0,
                vector_images: FxHashMap::default(),
                rasterized_vector_images: FxHashMap::default(),
                broken_image_icon_image: OnceCell::new(),
                paint_api: paint_api.clone(),
                pipeline_id,
                webview_id,
                key_cache: KeyCache::new(),
                svg_rasterization_task_store: SvgRasterizationTaskStore::default(),
            })),
            svg_id_image_id_map: Arc::new(Mutex::new(FxHashMap::default())),
            broken_image_icon_data: self.broken_image_icon_data.clone(),
            thread_pool: self.thread_pool.clone(),
            usvg_options: self.usvg_options.clone(),
            usvg_font_resolver: font_resolver,
            image_codec: self.image_decoder.clone(),
        })
    }
}

pub struct ImageCacheImpl {
    /// Per-[`ImageCache`] data.
    store: Arc<Mutex<ImageCacheStore>>,
    /// Maps an SVGElement uuid to a pending image id in the store
    svg_id_image_id_map: Arc<Mutex<FxHashMap<Uuid, PendingImageId>>>,
    /// The data to use for the broken image icon used when images cannot load.
    broken_image_icon_data: Arc<ResourceBytes>,
    /// Thread pool for image decoding. This is shared with other [`ImageCache`]s in the
    /// same process.
    thread_pool: Arc<ThreadPool>,
    /// The options for usvg. Contains a fontdb::Database and fontresolver.
    usvg_options: Arc<usvg::Options>,
    /// A font resolve used for resolving fonts when rasterizing SVGs.
    ///
    /// This is only used inside `usvg::Options` but is here so we can measure it.
    usvg_font_resolver: Arc<dyn FontResolver>,
    /// The [`ImageCodec`] instance we will use to decode and encode images.
    image_codec: Arc<dyn ImageCodec>,
}

impl ImageCache for ImageCacheImpl {
    fn memory_reports(&self, prefix: &str, ops: &mut MallocSizeOfOps) -> Vec<Report> {
        let store_size = self.store.lock().size_of(ops);
        let fontdb_size = self.usvg_options.conditional_size_of(ops);
        let broken_image_size = self.broken_image_icon_data.conditional_size_of(ops);
        let svg_id_map = self.svg_id_image_id_map.conditional_size_of(ops);
        let svg_font_resolver = self.usvg_font_resolver.size_of(ops);
        vec![
            Report {
                path: path![prefix, "image-cache", "cache"],
                kind: ReportKind::ExplicitJemallocHeapSize,
                size: store_size,
            },
            Report {
                path: path![prefix, "image-cache", "svg_id_map"],
                kind: ReportKind::ExplicitJemallocHeapSize,
                size: svg_id_map,
            },
            Report {
                path: path![prefix, "image-cache", "broken_image_icon"],
                kind: ReportKind::ExplicitJemallocHeapSize,
                size: broken_image_size,
            },
            Report {
                path: path![prefix, "image-cache", "svg_font_resolver"],
                kind: ReportKind::ExplicitJemallocHeapSize,
                size: svg_font_resolver,
            },
            Report {
                path: path![prefix, "image-cache", "usvg_options"],
                kind: ReportKind::ExplicitJemallocHeapSize,
                size: fontdb_size,
            },
        ]
    }

    #[cfg(feature = "test-util")]
    fn number_of_rasterize_tasks(&self) -> usize {
        self.store.lock().number_of_rasterize_tasks()
    }

    fn get_image_key(&self) -> Option<WebRenderImageKey> {
        let (paint_api, webview_id) = {
            let mut store = self.store.lock();
            if let KeyCacheState::Ready(ref mut cache) = store.key_cache.cache {
                if let Some(image_key) = cache.pop() {
                    return Some(image_key);
                }

                store.fetch_more_image_keys();
            }
            (store.paint_api.clone(), store.webview_id)
        };

        paint_api.generate_image_key_blocking(webview_id)
    }

    fn get_image(
        &self,
        url: ServoUrl,
        origin: ImmutableOrigin,
        cors_setting: Option<CorsSettings>,
    ) -> Option<Image> {
        let store = self.store.lock();
        let result = store.get_completed_image_if_available(url, origin, cors_setting);
        match result {
            Some(Ok((img, _))) => Some(img),
            _ => None,
        }
    }

    fn get_cached_image_status(
        &self,
        url: ServoUrl,
        origin: &ImmutableOrigin,
        cors_setting: Option<CorsSettings>,
    ) -> ImageCacheResult {
        let mut store = self.store.lock();
        if let Some(result) =
            store.get_completed_image_if_available(url.clone(), origin.clone(), cors_setting)
        {
            store.touch_completed_load(&(url.clone(), origin.clone(), cors_setting));
            match result {
                Ok((image, image_url)) => {
                    debug!("{} is available", url);
                    return ImageCacheResult::Available(ImageOrMetadataAvailable::ImageAvailable {
                        image,
                        url: image_url,
                    });
                },
                Err(()) => {
                    debug!("{} is not available", url);
                    return ImageCacheResult::FailedToLoadOrDecode;
                },
            }
        }

        let result = store
            .pending_loads
            .get_cached(url.clone(), origin, cors_setting);
        match result {
            CacheResult::Hit(key, pl) => match (&pl.result, &pl.metadata) {
                (&Some(Ok(_)), _) => ImageCacheResult::Pending(key),
                (&None, Some(meta)) => {
                    debug!("Metadata available for {} ({:?})", url, key);
                    ImageCacheResult::Available(ImageOrMetadataAvailable::MetadataAvailable(
                        *meta, key,
                    ))
                },
                (&Some(Err(_)), _) | (&None, &None) => {
                    debug!("{} ({:?}) is still pending", url, key);
                    ImageCacheResult::Pending(key)
                },
            },
            CacheResult::Miss(Some((key, _pl))) => {
                debug!("Should be requesting {} ({:?})", url, key);
                ImageCacheResult::ReadyForRequest(key)
            },
            CacheResult::Miss(None) => {
                debug!("Couldn't find an entry for {}", url);
                ImageCacheResult::FailedToLoadOrDecode
            },
        }
    }

    fn add_rasterization_complete_listener(
        &self,
        pipeline_id: PipelineId,
        image_id: PendingImageId,
        requested_size: DeviceIntSize,
        callback: ImageCacheResponseCallback,
    ) {
        {
            let mut store = self.store.lock();
            let key = (image_id, requested_size);
            if !store.vector_images.contains_key(&image_id) {
                warn!("Unknown image requested for rasterization for key {key:?}");
                return;
            };

            let Some(task) = store.rasterized_vector_images.get_mut(&key) else {
                warn!("Image rasterization task not found in the cache for key {key:?}");
                return;
            };

            // If `result` is `None`, the task is still pending.
            if task.result.is_none() {
                task.listeners.push((pipeline_id, callback));
                return;
            }
        }

        callback(ImageCacheResponseMessage::VectorImageRasterizationComplete(
            RasterizationCompleteResponse {
                pipeline_id,
                image_id,
                requested_size,
            },
        ));
    }

    fn rasterize_vector_image(
        &self,
        image_id: PendingImageId,
        requested_size: DeviceIntSize,
        svg_id: Option<Uuid>,
    ) -> RasterizationResult {
        let mut store = self.store.lock();
        let Some(vector_image) = store
            .vector_images
            .get(&image_id)
            .map(|entry| entry.data.clone())
        else {
            warn!("Unknown image id {image_id:?} requested for rasterization");
            return RasterizationResult::InvalidSvgParameters;
        };

        store.touch_vector_image(image_id);
        let key = (image_id, requested_size);
        let hit_result = store
            .rasterized_vector_images
            .entry(key)
            .or_default()
            .result
            .clone();
        if let Some(result) = hit_result {
            store.touch_rasterized_svg(image_id, requested_size);
            return RasterizationResult::Image(result);
        }

        if let Some(svg_id) = svg_id &&
            let Some(old_mapped_image_id) =
                self.svg_id_image_id_map.lock().insert(svg_id, image_id) &&
            old_mapped_image_id != image_id
        {
            // Remove all sizes for `old_mapped_image_id`, emit batched `DeleteImage`,
            // and release its vector/completed entries so GPU textures and RAM never leak.
            store.remove_all_for_vector_id(old_mapped_image_id);
        }

        let natural_size = vector_image.svg_tree.size().to_int_size();
        let natural_tinyskia_size = {
            let width = natural_size.width().min(MAX_SVG_PIXMAP_DIMENSION);
            let height = natural_size.height().min(MAX_SVG_PIXMAP_DIMENSION);
            tiny_skia::IntSize::from_wh(width, height)
        };
        let tinyskia_requested_size = {
            let width = requested_size
                .width
                .try_into()
                .unwrap_or(0)
                .min(MAX_SVG_PIXMAP_DIMENSION);
            let height = requested_size
                .height
                .try_into()
                .unwrap_or(0)
                .min(MAX_SVG_PIXMAP_DIMENSION);
            tiny_skia::IntSize::from_wh(width, height).or(natural_tinyskia_size)
        };
        let Some(tinyskia_requested_size) = tinyskia_requested_size else {
            debug!(
                "Asked for requested size {:?} which has zero size, and natural size {:?} has zero dimension. Not returning image",
                requested_size, natural_size
            );
            return RasterizationResult::InvalidSvgParameters;
        };

        if natural_tinyskia_size.is_none() {
            debug!("SVG natural size has zero dimension. Not returning image");
            return RasterizationResult::InvalidSvgParameters;
        }

        if store
            .svg_rasterization_task_store
            .is_or_set_being_rasterized(image_id, requested_size)
        {
            return RasterizationResult::PendingRasterization;
        }

        let store = self.store.clone();
        self.thread_pool.spawn(move || {
            let transform = tiny_skia::Transform::from_scale(
                tinyskia_requested_size.width() as f32 / natural_size.width() as f32,
                tinyskia_requested_size.height() as f32 / natural_size.height() as f32,
            );
            let Some(mut pixmap) = tiny_skia::Pixmap::new(
                tinyskia_requested_size.width(),
                tinyskia_requested_size.height(),
            ) else {
                warn!(
                    "Failed to allocate tiny_skia::Pixmap for SVG {image_id:?} at {tinyskia_requested_size:?}"
                );
                let mut store = store.lock();
                store.cleanup_failed_rasterization(image_id, requested_size);
                return;
            };

            // Some SVG documents, primarily ones created by fuzzers, can cause resvg to fail
            // assertions and panic. We catch any panics in `resvg::render` here so that we don't
            // crash the whole engine for such cases. In case of a panic, the completion listeners
            // added for this request will never get called.
            //
            // We also need to set `SUPPRESS_ABORT_IN_PANIC_HOOK` for the duration of the call
            // because servoshell registers a custom hook that intercepts the panic and crashes
            // the process when run in hard_fail mode.
            //
            // `AssertUnwindSafe` should be safe here since we will remove the `vector_image`
            // from `store.vector_images` and won't use it again. This assumes `resvg::render`
            // doesn't use internal global state that could become invalid after the panic.
            SUPPRESS_ABORT_IN_PANIC_HOOK.set(true);
            let resvg_result = std::panic::catch_unwind(AssertUnwindSafe(|| {
                resvg::render(&vector_image.svg_tree, transform, &mut pixmap.as_mut());

                let bytes = pixmap.take();
                let frame = ImageFrame {
                    delay: None,
                    byte_range: 0..bytes.len(),
                    width: tinyskia_requested_size.width(),
                    height: tinyskia_requested_size.height(),
                };

                RasterImage {
                    metadata: ImageMetadata {
                        width: tinyskia_requested_size.width(),
                        height: tinyskia_requested_size.height(),
                    },
                    format: PixelFormat::RGBA8,
                    frames: vec![frame],
                    bytes: Arc::new(bytes),
                    id: None,
                    cors_status: vector_image.cors_status,
                    load_time: None,
                    is_opaque: false,
                    loop_count: None,
                    cursor_hotspot: None,
                }
            }));
            SUPPRESS_ABORT_IN_PANIC_HOOK.set(false);

            match resvg_result {
                Ok(rasterized_image) => {
                    let mut store = store.lock();
                    store.load_image_with_keycache(PendingKey::Svg((
                        image_id,
                        rasterized_image,
                        requested_size,
                    )));
                },
                Err(_) => {
                    warn!("resvg panicked while rasterizing SVG image {image_id:?} at {requested_size:?}");
                    let mut store = store.lock();
                    store.cleanup_failed_rasterization(image_id, requested_size);
                },
            }
        });
        RasterizationResult::PendingRasterization
    }

    /// Add a new listener for the given pending image id. If the image is already present,
    /// the responder will still receive the expected response.
    fn add_listener(&self, listener: ImageLoadListener) {
        let mut store = self.store.lock();
        self.add_listener_with_store(&mut store, listener);
    }

    fn evict_completed_image(
        &self,
        url: &ServoUrl,
        origin: &ImmutableOrigin,
        cors_setting: &Option<CorsSettings>,
    ) {
        let mut store = self.store.lock();
        store.remove_loaded_image(url, origin, cors_setting);
    }

    fn evict_rasterized_image(&self, svg_id: &Uuid) {
        let mut store = self.store.lock();
        if let Some(mapped_image_id) = self.svg_id_image_id_map.lock().remove(svg_id) {
            store.pending_loads.remove(&mapped_image_id);
            store.remove_all_for_vector_id(mapped_image_id);
        }
    }

    /// Inform the image cache about a response for a pending request.
    fn notify_pending_response(&self, id: PendingImageId, action: FetchResponseMsg) {
        match (action, id) {
            (FetchResponseMsg::ProcessRequestBody(..), _) |
            (FetchResponseMsg::ProcessCspViolations(..), _) => (),
            (FetchResponseMsg::ProcessResponse(_, response), _) => {
                debug!("Received {:?} for {:?}", response.as_ref().map(|_| ()), id);
                let mut store = self.store.lock();
                if let Some(pending_load) = store.pending_loads.get_by_key_mut(&id) {
                    let (cors_status, metadata): (_, Option<Metadata>) = match response {
                        Ok(fetch_metadata) => {
                            (fetch_metadata.cors_status(), Some(fetch_metadata.into()))
                        },
                        Err(_) => (CorsStatus::Unsafe, None),
                    };
                    let (final_url, content_type) = metadata.map_or((None, None), |metadata| {
                        (
                            Some(metadata.final_url),
                            metadata
                                .content_type
                                .map(|content_type| content_type.into_inner().into()),
                        )
                    });
                    pending_load.final_url = final_url;
                    pending_load.content_type = content_type;
                    pending_load.cors_status = cors_status;
                } else {
                    debug!("Pending load for id {:?} already evicted from cache", id);
                }
            },
            (FetchResponseMsg::ProcessResponseChunk(_, data), _) => {
                debug!("Got some data for {:?}", id);
                let mut store = self.store.lock();
                if let Some(pending_load) = store.pending_loads.get_by_key_mut(&id) {
                    pending_load.bytes.extend_from_slice(&data);

                    // jmr0 TODO: possibly move to another task?
                    if pending_load.metadata.is_none() {
                        let mut reader = std::io::Cursor::new(pending_load.bytes.as_slice());
                        if let Ok(info) = imsz_from_reader(&mut reader) {
                            let img_metadata = ImageMetadata {
                                width: info.width as u32,
                                height: info.height as u32,
                            };
                            for listener in &pending_load.listeners {
                                listener.respond(ImageResponse::MetadataLoaded(img_metadata));
                            }
                            pending_load.metadata = Some(img_metadata);
                        }
                    }
                } else {
                    debug!("Pending load for id {:?} already evicted from cache", id);
                }
            },
            (FetchResponseMsg::ProcessResponseEOF(_, result, timing), key) => {
                debug!("Received EOF for {:?}", key);
                match result {
                    Ok(_) => {
                        let (bytes, cors_status, content_type) = {
                            let mut store = self.store.lock();
                            if let Some(pending_load) = store.pending_loads.get_by_key_mut(&id) {
                                pending_load.result = Some(Ok(()));
                                pending_load.response_end = Some(
                                    timing.response_end.unwrap_or_else(CrossProcessInstant::now),
                                );
                                debug!("Async decoding {} ({:?})", pending_load.url, key);
                                (
                                    pending_load.bytes.mark_complete(),
                                    pending_load.cors_status,
                                    pending_load.content_type.clone(),
                                )
                            } else {
                                debug!("Pending load for id {:?} already evicted from cache", id);
                                return;
                            }
                        };

                        let local_store = self.store.clone();
                        let usvg_options = self.usvg_options.clone();
                        let image_decoder = self.image_codec.clone();
                        let font_resolver = self.usvg_font_resolver.clone();
                        self.thread_pool.spawn(move || {
                            let msg = decode_bytes_sync(
                                image_decoder.as_ref(),
                                key,
                                &bytes,
                                cors_status,
                                content_type,
                                usvg_options,
                                font_resolver,
                            );
                            local_store.lock().handle_decoder(msg);
                        });
                    },
                    Err(error) => {
                        debug!("Processing error for {key:?}: {error:?}");
                        let mut store = self.store.lock();
                        store.complete_load(id, LoadResult::FailedToLoadOrDecode)
                    },
                }
            },
            (FetchResponseMsg::ProcessContentLength(_response_id, size), _key) => {
                let mut store = self.store.lock();
                if let Some(pending_load) = store.pending_loads.get_by_key_mut(&id) {
                    pending_load.bytes.set_capacity(size);
                }
            },
        }
    }

    /// This method does not block
    fn dispatch_fill_key_cache_with_batch_of_keys(&self, image_keys: Vec<WebRenderImageKey>) {
        // This is safe to do because of the following reason.
        // The only way this can be in a unwelcome state is the following chain of events
        // dispatch_fill_key -> get_image_key -> fetch_image_keys -> insert_keys_and_load_images.
        // However, we ignore all calls for this when the state is set to processing. Returning
        // the state to anything else enforces that we have the exclusive write access to the KeyCache.
        self.store.lock().key_cache.cache = KeyCacheState::Processing;

        let store = self.store.clone();
        self.thread_pool.spawn(move || {
            store.lock().insert_keys_and_load_images(image_keys);
        });
    }

    fn clear(&self) {
        self.store.lock().clear();
        *self.svg_id_image_id_map.lock() = Default::default();
    }

    fn get_broken_image_icon(&self) -> Option<Arc<RasterImage>> {
        let (paint_api, webview_id) = {
            let store = self.store.lock();
            if let Some(icon) = store.broken_image_icon_image.get() {
                return icon.clone();
            }
            (store.paint_api.clone(), store.webview_id)
        };

        let mut image = load_from_memory(
            self.image_codec.as_ref(),
            self.broken_image_icon_data.as_ref().as_ref(),
            CorsStatus::Unsafe,
        )
        .or_else(|| {
            load_from_memory(
                self.image_codec.as_ref(),
                FALLBACK_RIPPY,
                CorsStatus::Unsafe,
            )
        })?;
        let image_key = paint_api
            .generate_image_key_blocking(webview_id)
            .expect("Could not generate image key for broken image icon");
        set_webrender_image_key(&paint_api, &mut image, image_key);

        let mut initialized_here = false;
        let icon = {
            let store = self.store.lock();
            store
                .broken_image_icon_image
                .get_or_init(|| {
                    initialized_here = true;
                    Some(Arc::new(image))
                })
                .clone()
        };
        if !initialized_here {
            paint_api.update_images(
                webview_id.into(),
                vec![ImageUpdate::DeleteImage(image_key)].into(),
            );
        }
        icon
    }

    fn decode_image(&self, buffer: &[u8]) -> Option<DecodedRasterImage> {
        if buffer.is_empty() {
            return None;
        }
        self.image_codec.decode_image(buffer)
    }

    fn codec(&self) -> Arc<dyn ImageCodec> {
        self.image_codec.clone()
    }
}

impl ImageCacheStore {
    /// Clear the image cache.
    // Webrender currently does not care about keys that are loaded but do not have an image attached to it.
    fn clear(&mut self) {
        let deletions: smallvec::SmallVec<_> = self
            .completed_loads
            .values()
            .filter_map(|load| match &load.image_response {
                ImageResponse::Loaded(Image::Raster(image), _) => {
                    image.id.map(ImageUpdate::DeleteImage)
                },
                _ => None,
            })
            .chain(
                self.rasterized_vector_images
                    .values()
                    .filter_map(|task| task.result.as_ref()?.id.map(ImageUpdate::DeleteImage)),
            )
            .chain(
                self.broken_image_icon_image
                    .get()
                    .and_then(|icon| icon.as_ref())
                    .and_then(|icon| icon.id)
                    .map(ImageUpdate::DeleteImage),
            )
            .collect();
        if !deletions.is_empty() {
            self.paint_api
                .update_images(self.webview_id.into(), deletions);
        }
        // Clear these fields, since `clear()` will be called multiple times,
        // explicitly on pipeline close, and again on Drop (as a safeguard,
        // since we could forget to explicitly clear).
        self.completed_loads = Default::default();
        self.completed_load_id_to_key = Default::default();
        self.lru_queue = Default::default();
        self.next_lru_seq = 0;
        self.cached_bytes = 0;
        self.vector_images = Default::default();
        self.rasterized_vector_images = Default::default();
        self.svg_rasterization_task_store = Default::default();
        self.pending_loads = Default::default();
        self.key_cache = Default::default();

        let _ = self.broken_image_icon_image.take();
    }
}

impl Drop for ImageCacheStore {
    fn drop(&mut self) {
        self.clear();
    }
}

impl ImageCacheImpl {
    /// Require self.store.lock() before calling.
    fn add_listener_with_store(&self, store: &mut ImageCacheStore, listener: ImageLoadListener) {
        let id = listener.id;
        if let Some(load) = store.pending_loads.get_by_key_mut(&id) {
            if let Some(ref metadata) = load.metadata {
                listener.respond(ImageResponse::MetadataLoaded(*metadata));
            }
            load.add_listener(listener);
            return;
        }
        if let Some(key) = store.completed_load_id_to_key.get(&id).cloned() &&
            let Some(load) = store.completed_loads.get(&key)
        {
            listener.respond(load.image_response.clone());
            return;
        }
        warn!("Couldn't find cached entry for listener {:?}", id);
    }
}
