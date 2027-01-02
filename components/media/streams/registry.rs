/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use malloc_size_of_derive::MallocSizeOf;
use rustc_hash::FxHashMap;
use servo_media_traits::ClientContextId;
use uuid::Uuid;

use super::MediaStream;

type RegisteredMediaStream = Arc<Mutex<dyn MediaStream>>;

#[derive(Default)]
struct MediaStreamsRegistry {
    streams: FxHashMap<MediaStreamId, RegisteredMediaStream>,
    by_context: FxHashMap<ClientContextId, Vec<MediaStreamId>>,
    stream_context: FxHashMap<MediaStreamId, ClientContextId>,
}

impl MediaStreamsRegistry {
    fn remove_one(&mut self, stream: &MediaStreamId) -> Option<RegisteredMediaStream> {
        let removed = self.streams.remove(stream);
        if let Some(ctx) = self.stream_context.remove(stream) {
            if let Some(ids) = self.by_context.get_mut(&ctx) {
                ids.retain(|id| id != stream);
                if ids.is_empty() {
                    self.by_context.remove(&ctx);
                }
            }
        }
        removed
    }

    fn maybe_shrink(&mut self) {
        if self.streams.is_empty() {
            if self.streams.capacity() > 0 {
                self.streams.shrink_to_fit();
            }
            if self.by_context.capacity() > 0 {
                self.by_context.shrink_to_fit();
            }
            if self.stream_context.capacity() > 0 {
                self.stream_context.shrink_to_fit();
            }
        } else {
            if self.streams.capacity() > 64 && self.streams.len() * 4 < self.streams.capacity() {
                self.streams.shrink_to_fit();
            }
            if self.by_context.capacity() > 32
                && self.by_context.len() * 4 < self.by_context.capacity()
            {
                self.by_context.shrink_to_fit();
            }
            if self.stream_context.capacity() > 64
                && self.stream_context.len() * 4 < self.stream_context.capacity()
            {
                self.stream_context.shrink_to_fit();
            }
        }
    }
}

static MEDIA_STREAMS_REGISTRY: LazyLock<Mutex<MediaStreamsRegistry>> =
    LazyLock::new(|| Mutex::new(MediaStreamsRegistry::default()));

fn lock_registry() -> MutexGuard<'static, MediaStreamsRegistry> {
    MEDIA_STREAMS_REGISTRY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Clone, Copy, Debug, Hash, Eq, PartialEq, MallocSizeOf)]
pub struct MediaStreamId(Uuid);
impl MediaStreamId {
    pub fn new() -> MediaStreamId {
        Self(Uuid::new_v4())
    }

    pub fn id(self) -> Uuid {
        self.0
    }
}

impl Default for MediaStreamId {
    fn default() -> Self {
        Self::new()
    }
}

pub fn register_stream(stream: Arc<Mutex<dyn MediaStream>>) -> MediaStreamId {
    let id = MediaStreamId::new();
    stream
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .set_id(id);
    lock_registry().streams.insert(id, stream);
    id
}

pub fn register_stream_for_context(
    context: ClientContextId,
    stream: Arc<Mutex<dyn MediaStream>>,
) -> MediaStreamId {
    let id = MediaStreamId::new();
    stream
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .set_id(id);
    let mut registry = lock_registry();
    registry.streams.insert(id, stream);
    registry.stream_context.insert(id, context);
    registry.by_context.entry(context).or_default().push(id);
    id
}

pub fn associate_stream_context(stream: &MediaStreamId, context: ClientContextId) {
    let mut registry = lock_registry();
    if !registry.streams.contains_key(stream) {
        return;
    }
    if let Some(prev) = registry.stream_context.insert(*stream, context) {
        if prev == context {
            return;
        }
        if let Some(ids) = registry.by_context.get_mut(&prev) {
            ids.retain(|id| id != stream);
            if ids.is_empty() {
                registry.by_context.remove(&prev);
            }
        }
    }
    let list = registry.by_context.entry(context).or_default();
    if !list.contains(stream) {
        list.push(*stream);
    }
}

pub fn unregister_stream(stream: &MediaStreamId) {
    // Drop the removed stream outside the registry lock so `MediaStream::drop`
    // (e.g. hardware capture teardown or re-entrant `unregister_stream`) can
    // never deadlock.
    let _removed = {
        let mut registry = lock_registry();
        let removed = registry.remove_one(stream);
        registry.maybe_shrink();
        removed
    };
}

pub fn unregister_streams(streams: &[MediaStreamId]) -> usize {
    if streams.is_empty() {
        return 0;
    }
    let removed = {
        let mut registry = lock_registry();
        let mut out = Vec::with_capacity(streams.len());
        for id in streams {
            if let Some(stream) = registry.remove_one(id) {
                out.push(stream);
            }
        }
        registry.maybe_shrink();
        out
    };
    let count = removed.len();
    drop(removed);
    count
}

pub fn unregister_streams_for_context(context: &ClientContextId) -> usize {
    let removed = {
        let mut registry = lock_registry();
        let ids = registry.by_context.remove(context).unwrap_or_default();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            registry.stream_context.remove(&id);
            if let Some(stream) = registry.streams.remove(&id) {
                out.push(stream);
            }
        }
        registry.maybe_shrink();
        out
    };
    let count = removed.len();
    drop(removed);
    count
}

pub fn unregister_all_streams() -> usize {
    let removed: Vec<RegisteredMediaStream> = {
        let mut registry = lock_registry();
        registry.by_context.clear();
        registry.stream_context.clear();
        let out: Vec<_> = registry.streams.drain().map(|(_, s)| s).collect();
        registry.maybe_shrink();
        out
    };
    let count = removed.len();
    drop(removed);
    count
}

pub fn get_stream(stream: &MediaStreamId) -> Option<Arc<Mutex<dyn MediaStream>>> {
    lock_registry().streams.get(stream).cloned()
}
