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
use windows_reactor::EncodedImage;

use crate::config::{RowKind, RowModel, Thumbnail as RawThumbnail, VISIBLE_ROWS};
use crate::events::{UiEvent, UiSender};
use crate::platform::image;

/// Cached thumbnail storing a shared [`EncodedImage`] so `windows-reactor`
/// hits its `Arc::ptr_eq` fast path and reuses decoded `BitmapImage`s.
#[derive(Clone)]
pub struct Thumbnail {
    pub encoded: EncodedImage,
    pub width: u32,
    pub height: u32,
}

impl Thumbnail {
    pub fn from_raw(raw: RawThumbnail) -> Self {
        Self {
            encoded: EncodedImage::new(raw.png),
            width: raw.width,
            height: raw.height,
        }
    }
}

impl PartialEq for Thumbnail {
    fn eq(&self, other: &Self) -> bool {
        self.width == other.width
            && self.height == other.height
            && self.encoded == other.encoded
    }
}

const PREFETCH_ROWS: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ThumbnailJob {
    id: i64,
    token: u64,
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

    #[cfg(test)]
    pub fn budget(&self) -> usize {
        self.budget
    }

    #[cfg(test)]
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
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
        let bytes = decoded_bytes(image.encoded.as_bytes()).max(image.encoded.as_bytes().len());
        if bytes > self.budget {
            return image;
        }
        while self.bytes.saturating_add(bytes) > self.budget {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(entry) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(entry.bytes);
            }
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
    running: Option<ThumbnailJob>,
    cache: ThumbnailCache,
    failed: HashSet<i64>,
    stopped: bool,
}

impl State {
    fn request(
        &mut self,
        rows: &[RowModel],
        thumbnails: &HashMap<i64, Arc<Thumbnail>>,
        first: usize,
        visible: usize,
        token: u64,
    ) -> (HashSet<i64>, Vec<(i64, Arc<Thumbnail>)>) {
        self.pending.clear();
        let first = first.min(rows.len());
        // A partially visible row can straddle either edge of the viewport.
        let end = (first + visible.min(*VISIBLE_ROWS.end() + 1)).min(rows.len());
        let start = first.saturating_sub(PREFETCH_ROWS);
        let stop = (end + PREFETCH_ROWS).min(rows.len());
        if first == end {
            self.running = None;
            return (HashSet::new(), Vec::new());
        }
        let keep = rows[start..stop]
            .iter()
            .filter(|row| row.kind == RowKind::Image)
            .map(|row| row.summary.id)
            .collect();

        // Reuse a decode across scroll events only while the same ID remains wanted.
        let running = self.running.take();
        let mut cached_hits = Vec::new();
        let indices = (first..end).chain(end..stop).chain((start..first).rev());
        for index in indices {
            let row = &rows[index];
            let id = row.summary.id;
            if row.kind != RowKind::Image
                || thumbnails.contains_key(&id)
                || self.failed.contains(&id)
            {
                continue;
            }
            if let Some(image) = self.cache.get(id) {
                cached_hits.push((id, image));
                continue;
            }
            let job = ThumbnailJob { id, token };
            if running.is_some_and(|active| active.id == job.id) {
                self.running = Some(job);
            } else {
                self.pending.push_back(job);
            }
        }
        (keep, cached_hits)
    }

    fn cancel(&mut self) {
        self.pending.clear();
        self.running = None;
    }

    fn invalidate(&mut self, id: i64) {
        if self.running.is_some_and(|job| job.id == id) {
            self.running = None;
        }
        self.cache.invalidate(id);
        self.failed.remove(&id);
        self.pending.retain(|job| job.id != id);
    }

    fn clear(&mut self) {
        self.pending.clear();
        self.running = None;
        self.cache.clear();
        self.failed.clear();
    }

    fn next(&mut self) -> Option<i64> {
        let job = self.pending.pop_front()?;
        self.running = Some(job);
        Some(job.id)
    }

    fn finish(&mut self, decoded: Option<Thumbnail>) -> Option<UiEvent> {
        let ThumbnailJob { id, token } = self.running.take()?;
        let image = match decoded {
            Some(thumbnail) => {
                self.failed.remove(&id);
                Some(self.cache.insert(id, thumbnail))
            }
            None => {
                self.failed.insert(id);
                None
            }
        };
        Some(UiEvent::ThumbnailReady { id, token, image })
    }
}

#[derive(Default)]
pub struct ThumbnailQueue {
    state: Arc<Mutex<State>>,
    ready: Arc<Condvar>,
}

impl ThumbnailQueue {
    pub fn new(history: Arc<History>, ui: UiSender) -> Arc<Self> {
        let queue = Arc::new(Self::default());
        let state = Arc::clone(&queue.state);
        let ready = Arc::clone(&queue.ready);
        let spawned = thread::Builder::new()
            .name("clipmini-thumbnails".into())
            .spawn(move || {
                loop {
                    let mut guard = state.lock().unwrap_or_else(|error| error.into_inner());
                    while guard.pending.is_empty() && !guard.stopped {
                        guard = ready.wait(guard).unwrap_or_else(|error| error.into_inner());
                    }
                    let Some(id) = guard.next() else { return };
                    let event = if let Some(image) = guard.cache.get(id) {
                        let job = guard.running.take().unwrap();
                        Some(UiEvent::ThumbnailReady {
                            id,
                            token: job.token,
                            image: Some(image),
                        })
                    } else {
                        drop(guard);
                        let decoded = load(&history, id, &state);
                        state
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .finish(decoded)
                    };
                    if let Some(event) = event
                        && !ui.send(event)
                    {
                        return;
                    }
                }
            });
        if let Err(error) = spawned {
            eprintln!("Failed to start thumbnail worker: {error}");
            queue.lock().stopped = true;
        }
        queue
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn request(
        &self,
        rows: &[RowModel],
        thumbnails: &HashMap<i64, Arc<Thumbnail>>,
        first: usize,
        visible: usize,
        token: u64,
    ) -> (HashSet<i64>, Vec<(i64, Arc<Thumbnail>)>) {
        let mut state = self.lock();
        if state.stopped {
            return (HashSet::new(), Vec::new());
        }
        let result = state.request(rows, thumbnails, first, visible, token);
        if !state.pending.is_empty() {
            self.ready.notify_one();
        }
        result
    }

    pub fn cancel(&self) {
        self.lock().cancel();
    }

    pub fn invalidate(&self, id: i64) {
        self.lock().invalidate(id);
    }

    pub fn clear(&self) {
        self.lock().clear();
    }
}

impl Drop for ThumbnailQueue {
    fn drop(&mut self) {
        let mut state = self.lock();
        state.clear();
        state.stopped = true;
        self.ready.notify_one();
    }
}

fn load(history: &History, id: i64, state: &Mutex<State>) -> Option<Thumbnail> {
    let capture = history.load_first_matching(id, &[UTI_PNG]).ok().flatten()?;
    state
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .running?;
    let png = capture
        .representations
        .iter()
        .find(|rep| rep.uti == UTI_PNG)?;
    image::thumbnail_png(&png.data, image::default_thumbnail_edge()).map(Thumbnail::from_raw)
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
            encoded: EncodedImage::new(encoded.into_inner()),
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

    fn rows() -> Vec<RowModel> {
        (0..100)
            .map(|id| RowModel {
                summary: clipmini::EntrySummary {
                    id,
                    created_at: id,
                    source_app: None,
                    kind: clipmini::EntryKind::Image,
                    mode: clipmini::SaveMode::Standard,
                    summary: String::new(),
                    size_bytes: 0,
                    has_text: false,
                },
                display_title: String::new(),
                hit: None,
                source_label: String::new(),
                time_label: String::new(),
                kind: RowKind::Image,
            })
            .collect()
    }

    #[test]
    fn hundred_images_prioritize_visible_rows_and_bound_prefetch() {
        let mut rows = rows();
        let mut thumbnails = HashMap::new();
        let mut state = State::default();
        let (keep, hits) = state.request(&rows, &thumbnails, 0, 7, 1);
        assert!(hits.is_empty());
        assert_eq!(keep, (0..9).collect::<HashSet<_>>());
        assert_eq!(state.pending.len(), 9);
        assert_eq!(state.next(), Some(0));
        thumbnails.insert(0, Arc::new(thumbnail(16, 16)));
        rows[51].kind = RowKind::Text;
        thumbnails.insert(52, Arc::new(thumbnail(16, 16)));
        let (keep, hits) = state.request(&rows, &thumbnails, 50, 5, 2);
        assert!(hits.is_empty());
        assert_eq!(
            keep,
            [48, 49, 50, 52, 53, 54, 55, 56]
                .into_iter()
                .collect::<HashSet<_>>()
        );
        assert_eq!(
            state.pending.iter().map(|job| job.id).collect::<Vec<_>>(),
            [50, 53, 54, 55, 56, 49, 48]
        );
        assert!(state.finish(Some(thumbnail(16, 16))).is_none());
        assert!(state.cache.is_empty());
        let (keep, _) = state.request(&rows, &thumbnails, 99, 7, 3);
        assert_eq!(keep, [97, 98, 99].into_iter().collect::<HashSet<_>>());
        assert_eq!(state.pending.len(), 3);
        let (keep, hits) = state.request(&rows, &thumbnails, 0, 0, 4);
        assert!(keep.is_empty());
        assert!(hits.is_empty());
        assert!(state.pending.is_empty());
        assert_eq!(thumbnails.len(), 2);
    }

    #[test]
    fn overlapping_viewports_reuse_running_job_and_revoke_deleted_or_closed_results() {
        let rows = rows();
        let mut state = State::default();
        let thumbnails = HashMap::new();
        let (keep, _) = state.request(&rows, &thumbnails, 0, 7, 1);
        assert_eq!(keep, (0..9).collect::<HashSet<_>>());
        assert_eq!(state.next(), Some(0));
        let (keep, _) = state.request(&rows, &thumbnails, 1, 7, 2);
        assert_eq!(keep, (0..10).collect::<HashSet<_>>());
        assert!(state.pending.iter().all(|job| job.id != 0));
        assert!(matches!(
            state.finish(Some(thumbnail(32, 32))),
            Some(UiEvent::ThumbnailReady {
                id: 0,
                token: 2,
                ..
            })
        ));
        assert_eq!(state.next(), Some(1));
        state.invalidate(1);
        let (keep, hits) = state.request(&rows, &thumbnails, 0, 4, 3);
        assert_eq!(keep, (0..6).collect::<HashSet<_>>());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, 0);
        assert!(state.finish(Some(thumbnail(32, 32))).is_none());
        assert_eq!(state.cache.len(), 1);
        assert_eq!(state.next(), Some(1));
        state.clear();
        assert!(state.finish(Some(thumbnail(32, 32))).is_none());
        assert!(state.pending.is_empty());
        assert_eq!(state.cache.bytes(), 0);
    }

    #[test]
    fn keep_set_covers_only_image_rows_inside_window() {
        let mut rows = rows();
        rows[9].kind = RowKind::Text;
        let mut thumbnails = HashMap::new();
        thumbnails.insert(20, Arc::new(thumbnail(16, 16)));
        let mut state = State::default();
        // first=10, visible=5, start=8, end=15, stop=17.
        let (keep, _) = state.request(&rows, &thumbnails, 10, 5, 1);
        assert_eq!(
            keep,
            (8..17)
                .filter(|&id| id != 9)
                .collect::<HashSet<_>>()
        );
        assert!(!keep.contains(&20));
        assert!(!keep.contains(&7));
        assert!(keep.contains(&10));
    }

    #[test]
    fn cancel_preserves_cache_and_failed_while_warm_hits_skip_queue() {
        let rows = rows();
        let mut thumbnails = HashMap::new();
        let mut state = State::default();
        let cached = state.cache.insert(1, thumbnail(16, 16));
        state.failed.insert(2);

        let (keep, hits) = state.request(&rows, &thumbnails, 0, 4, 1);
        assert_eq!(keep, (0..6).collect::<HashSet<_>>());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, 1);
        assert!(Arc::ptr_eq(&hits[0].1, &cached));
        // Cached id 1 and failed id 2 must not be queued.
        assert_eq!(
            state.pending.iter().map(|job| job.id).collect::<Vec<_>>(),
            [0, 3, 4, 5]
        );

        // If caller already holds id 1, it is not returned again as a hit.
        thumbnails.insert(1, Arc::clone(&cached));
        let (_, hits) = state.request(&rows, &thumbnails, 0, 4, 2);
        assert!(hits.is_empty());

        assert_eq!(state.next(), Some(0));
        state.cancel();
        assert!(state.pending.is_empty());
        assert!(state.running.is_none());
        assert!(state.finish(Some(thumbnail(16, 16))).is_none());
        assert!(state.cache.get(1).is_some());
        assert!(state.failed.contains(&2));
    }

    #[test]
    fn failed_ids_are_skipped_until_invalidated_or_cleared_and_share_arc() {
        let rows = rows();
        let thumbnails = HashMap::new();
        let mut state = State::default();

        // First request schedules id 0; genuine decode failure records it.
        state.request(&rows, &thumbnails, 0, 2, 1);
        assert_eq!(state.next(), Some(0));
        let event = state.finish(None);
        assert!(matches!(
            event,
            Some(UiEvent::ThumbnailReady {
                id: 0,
                token: 1,
                image: None
            })
        ));
        assert!(state.failed.contains(&0));

        // Subsequent scroll skips failed id 0.
        state.request(&rows, &thumbnails, 0, 2, 2);
        assert!(state.pending.iter().all(|job| job.id != 0));

        // Cancelled job does NOT record id as failed.
        assert_eq!(state.next(), Some(1));
        state.request(&rows, &thumbnails, 10, 1, 3); // outside prefetch window; clears running id 1
        assert!(state.finish(None).is_none());
        assert!(!state.failed.contains(&1));

        // Invalidating failed id 0 allows retry.
        state.invalidate(0);
        assert!(!state.failed.contains(&0));
        state.request(&rows, &thumbnails, 0, 1, 4);
        assert_eq!(state.next(), Some(0));
        let Some(UiEvent::ThumbnailReady {
            id: 0,
            image: Some(first),
            ..
        }) = state.finish(Some(thumbnail(16, 16)))
        else {
            panic!("expected cached Arc<Thumbnail>")
        };
        let cached = state.cache.get(0).expect("entry cached");
        assert!(Arc::ptr_eq(&first, &cached));
        assert!(first.encoded == cached.encoded);

        // Clearing resets failed set too.
        state.failed.insert(5);
        state.clear();
        assert!(state.failed.is_empty());
    }
}
