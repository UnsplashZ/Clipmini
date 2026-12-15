//! Background thumbnail decoding with a bounded in-memory cache.
//!
//! The UI thread only queues IDs. The worker loads the entry, finds its
//! `public.png` representation and decodes a bounded thumbnail. The cache is
//! charged in decoded pixels, so encoded PNG size cannot hide memory use.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use clipmini::constants::THUMBNAIL_CACHE_BYTES;
use clipmini::{History, UTI_PNG};

use crate::config::Thumbnail;
use crate::events::{UiEvent, UiSender};
use crate::platform::image;

/// One thumbnail request. `token` lets the panel discard results for a row
/// that is no longer hovered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThumbnailJob {
    pub id: i64,
    pub token: u64,
}

struct CachedThumbnail {
    image: Arc<Thumbnail>,
    bytes: usize,
}

/// LRU cache bounded by decoded bytes, not by entry count.
pub struct ThumbnailCache {
    budget: usize,
    bytes: usize,
    order: VecDeque<i64>,
    entries: HashMap<i64, CachedThumbnail>,
}

impl Default for ThumbnailCache {
    fn default() -> Self {
        Self::new(THUMBNAIL_CACHE_BYTES)
    }
}

impl ThumbnailCache {
    pub fn new(budget: usize) -> Self {
        Self {
            budget,
            bytes: 0,
            order: VecDeque::new(),
            entries: HashMap::new(),
        }
    }

    pub fn budget(&self) -> usize {
        self.budget
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&mut self, id: i64) -> Option<Arc<Thumbnail>> {
        let image = Arc::clone(&self.entries.get(&id)?.image);
        if let Some(index) = self.order.iter().position(|&key| key == id) {
            self.order.remove(index);
        }
        self.order.push_back(id);
        Some(image)
    }

    /// Caches `image` under `id`, evicting the least recently used entries.
    /// A thumbnail larger than the whole budget is returned without caching.
    pub fn insert(&mut self, id: i64, image: Thumbnail) -> Arc<Thumbnail> {
        let image = Arc::new(image);
        self.remove(id);
        let bytes = decoded_bytes(&image.png);
        if bytes > self.budget {
            return image;
        }
        while self.bytes.saturating_add(bytes) > self.budget {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.remove(oldest);
        }
        self.bytes = self.bytes.saturating_add(bytes);
        self.order.push_back(id);
        self.entries.insert(
            id,
            CachedThumbnail {
                image: Arc::clone(&image),
                bytes,
            },
        );
        image
    }

    pub fn invalidate(&mut self, id: i64) {
        self.remove(id);
    }

    pub fn clear(&mut self) {
        self.bytes = 0;
        self.order.clear();
        self.entries.clear();
    }

    fn remove(&mut self, id: i64) {
        if let Some(entry) = self.entries.remove(&id) {
            self.bytes = self.bytes.saturating_sub(entry.bytes);
        }
        if let Some(index) = self.order.iter().position(|&key| key == id) {
            self.order.remove(index);
        }
    }
}

/// RGBA bytes of the encoded thumbnail. Header-only decode, no full image.
fn decoded_bytes(png: &[u8]) -> usize {
    image::dimensions(png)
        .map(|(width, height)| {
            (width as usize)
                .saturating_mul(height as usize)
                .saturating_mul(4)
        })
        .unwrap_or(png.len())
}

#[derive(Default)]
struct State {
    pending: VecDeque<ThumbnailJob>,
    revoked: HashSet<i64>,
    generation: u64,
    cache: ThumbnailCache,
}

/// Thumbnail worker handle. Clone the `Arc` to share it with the panel.
pub struct ThumbnailQueue {
    history: Arc<History>,
    ui: UiSender,
    state: Mutex<State>,
    ready: Condvar,
}

impl ThumbnailQueue {
    pub fn new(history: Arc<History>, ui: UiSender) -> Arc<Self> {
        let queue = Arc::new(Self {
            history,
            ui,
            state: Mutex::new(State::default()),
            ready: Condvar::new(),
        });
        let worker = Arc::clone(&queue);
        thread::Builder::new()
            .name("clipmini-thumbnails".into())
            .spawn(move || worker.run())
            .ok();
        queue
    }

    /// Queues a request behind the ones already waiting. A row requested again
    /// keeps one slot; the running decode finishes and publishes under its own
    /// token before the queue moves on.
    pub fn push(&self, job: ThumbnailJob) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.revoked.remove(&job.id);
        state.pending.retain(|queued| queued.id != job.id);
        state.pending.push_back(job);
        drop(state);
        self.ready.notify_one();
    }

    /// Drops a cached thumbnail and prevents an in-flight decode from caching
    /// or publishing it again.
    pub fn invalidate(&self, id: i64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.revoked.insert(id);
        state.cache.invalidate(id);
        state.pending.retain(|job| job.id != id);
    }

    pub fn clear(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.pending.clear();
        state.cache.clear();
        state.revoked.clear();
        state.generation = state.generation.wrapping_add(1);
    }

    fn run(&self) {
        loop {
            let (job, generation) = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                loop {
                    if let Some(job) = state.pending.pop_front() {
                        break (job, state.generation);
                    }
                    state = self
                        .ready
                        .wait(state)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
            };
            self.execute(job, generation);
        }
    }

    fn execute(&self, job: ThumbnailJob, generation: u64) {
        let token = job.token;

        let cached = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.generation != generation || state.revoked.contains(&job.id) {
                return;
            }
            state.cache.get(job.id)
        };
        if let Some(cached) = cached {
            if self.still_wanted(job.id, generation) {
                let _ = self.ui.send(UiEvent::ThumbnailReady {
                    id: job.id,
                    token,
                    image: Some((*cached).clone()),
                });
            }
            return;
        }

        let decoded = self.load(job.id);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.generation != generation || state.revoked.contains(&job.id) {
            return;
        }
        let image = match decoded {
            Some(thumbnail) => Some((*state.cache.insert(job.id, thumbnail)).clone()),
            None => None,
        };
        drop(state);
        let _ = self.ui.send(UiEvent::ThumbnailReady {
            id: job.id,
            token,
            image,
        });
    }

    fn still_wanted(&self, id: i64, generation: u64) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.generation == generation && !state.revoked.contains(&id)
    }

    fn load(&self, id: i64) -> Option<Thumbnail> {
        let capture = self.history.load(id).ok().flatten()?;
        let png = capture
            .representations
            .iter()
            .find(|representation| representation.uti == UTI_PNG)?;
        image::thumbnail_png(&png.data, image::default_thumbnail_edge())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thumbnail(width: u32, height: u32) -> Thumbnail {
        let image = ::image::DynamicImage::ImageRgba8(::image::RgbaImage::new(width, height));
        let mut encoded = std::io::Cursor::new(Vec::new());
        image
            .write_to(&mut encoded, ::image::ImageFormat::Png)
            .expect("encode test thumbnail");
        Thumbnail {
            png: encoded.into_inner(),
            width,
            height,
        }
    }

    const EDGE_BYTES: usize = 64 * 64 * 4;

    #[test]
    fn default_budget_is_eight_mebibytes() {
        assert_eq!(ThumbnailCache::default().budget(), 8 * 1024 * 1024);
        assert_eq!(THUMBNAIL_CACHE_BYTES, 8 * 1024 * 1024);
    }

    #[test]
    fn cache_stays_within_byte_budget_and_evicts_oldest() {
        let mut cache = ThumbnailCache::new(8 * EDGE_BYTES);
        for id in 0..20 {
            cache.insert(id, thumbnail(64, 64));
        }
        assert!(cache.bytes() <= cache.budget());
        assert_eq!(cache.len(), 8);
        assert_eq!(cache.bytes(), 8 * EDGE_BYTES);
        assert!(cache.get(0).is_none());
        assert!(cache.get(19).is_some());
    }

    #[test]
    fn oversized_thumbnail_is_not_cached() {
        let mut cache = ThumbnailCache::new(EDGE_BYTES);
        let decoded = cache.insert(1, thumbnail(128, 128));
        assert_eq!(decoded.width, 128);
        assert!(cache.is_empty());
        assert_eq!(cache.bytes(), 0);
        assert!(cache.get(1).is_none());
    }

    #[test]
    fn replacing_an_entry_does_not_double_count() {
        let mut cache = ThumbnailCache::new(4 * EDGE_BYTES);
        cache.insert(1, thumbnail(64, 64));
        cache.insert(1, thumbnail(64, 64));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.bytes(), EDGE_BYTES);

        cache.insert(1, thumbnail(32, 32));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.bytes(), 32 * 32 * 4);
    }

    #[test]
    fn recency_and_invalidation_release_bytes() {
        let mut cache = ThumbnailCache::new(3 * EDGE_BYTES);
        cache.insert(1, thumbnail(64, 64));
        cache.insert(2, thumbnail(64, 64));
        cache.insert(3, thumbnail(64, 64));
        assert!(cache.get(1).is_some());
        cache.insert(4, thumbnail(64, 64));
        // 1 was touched, so 2 is the eviction candidate.
        assert!(cache.get(1).is_some());
        assert!(cache.get(2).is_none());
        assert_eq!(cache.len(), 3);

        cache.invalidate(1);
        assert!(cache.get(1).is_none());
        assert_eq!(cache.bytes(), 2 * EDGE_BYTES);
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.bytes(), 0);
    }
}
