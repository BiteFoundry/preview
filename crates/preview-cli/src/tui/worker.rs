//! Background page rendering: one thread, a generation counter and a page RGBA LRU.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};

use preview_core::image_svg::{MAX_DECODED_RGBA_BYTES, MAX_IMAGE_DIM};
use preview_core::pdf::{self, Pdf, RenderCache};
use preview_core::{FileKind, RenderedPage, Source};

/// Page RGBA kept for paging back and forth.
pub const CACHE_BYTES: usize = 64 << 20;

/// Document id, 0-based page and requested dpi bits.
pub type Key = (u64, usize, u32);

struct Job {
    generation: u64,
    doc: u64,
    source: Source,
    page: usize,
    dpi: f32,
}

struct Done {
    generation: u64,
    key: Key,
    result: Result<Arc<RenderedPage>, String>,
}

/// UI-side handle: queues renders and collects their results.
pub struct Renderer {
    jobs: Sender<Job>,
    done: Receiver<Done>,
    generation: u64,
    /// The page the UI is waiting for.
    wanted: Option<Key>,
    /// The latest result for `wanted`, kept even when it is too large for the cache.
    current: Option<(Key, Result<Arc<RenderedPage>, String>)>,
    /// The page whose neighbours were last prefetched.
    prefetched: Option<Key>,
    pub cache: PageCache,
}

impl Renderer {
    pub fn new(password: String) -> Self {
        let (jobs, rx) = mpsc::channel();
        let (tx, done) = mpsc::channel();
        std::thread::spawn(move || work(&rx, &tx, &password));
        Self {
            jobs,
            done,
            generation: 0,
            wanted: None,
            current: None,
            prefetched: None,
            cache: PageCache::new(CACHE_BYTES),
        }
    }

    /// The rendered page for `key` once available; queues it (dropping older requests) otherwise.
    /// The first time a page is shown its neighbours are prefetched, unless it was too large to
    /// cache.
    pub fn page(
        &mut self,
        source: &Source,
        key: Key,
        pages: usize,
    ) -> Option<Result<Arc<RenderedPage>, String>> {
        let hit = match &self.current {
            Some((k, result)) if *k == key => Some(result.clone()),
            _ => self.cache.get(key).map(Ok),
        };
        let Some(hit) = hit else {
            if self.wanted != Some(key) {
                self.generation += 1;
                self.wanted = Some(key);
                self.send(source, key);
            }
            return None;
        };
        self.wanted = None;
        if self.prefetched != Some(key) {
            self.prefetched = Some(key);
            self.generation += 1;
            let (doc, page, dpi) = key;
            if hit.as_ref().is_ok_and(|p| p.rgba.len() <= CACHE_BYTES) {
                for near in [page + 1, page.wrapping_sub(1)] {
                    if near < pages && !self.cache.contains((doc, near, dpi)) {
                        self.send(source, (doc, near, dpi));
                    }
                }
            }
        }
        Some(hit)
    }

    /// A render is queued or running for the page on screen.
    pub fn waiting(&self) -> bool {
        self.wanted.is_some()
    }

    /// Collects finished renders; true when the page on screen arrived.
    pub fn poll(&mut self) -> bool {
        let mut arrived = false;
        while let Ok(done) = self.done.try_recv() {
            if done.generation != self.generation {
                continue;
            }
            if let Ok(page) = &done.result {
                self.cache.insert(done.key, page.clone());
            }
            if self.wanted == Some(done.key) {
                self.wanted = None;
                self.current = Some((done.key, done.result));
                arrived = true;
            }
        }
        arrived
    }

    fn send(&self, source: &Source, (doc, page, dpi): Key) {
        let _ = self.jobs.send(Job {
            generation: self.generation,
            doc,
            source: source.clone(),
            page,
            dpi: f32::from_bits(dpi),
        });
    }
}

fn work(rx: &Receiver<Job>, tx: &Sender<Done>, password: &str) {
    let mut queue = VecDeque::new();
    while let Some(first) = next_job(rx, &mut queue) {
        if first.source.kind != FileKind::Pdf {
            let result = first.source.render(first.page, first.dpi, password);
            if !reply(tx, &first, result) {
                return;
            }
            continue;
        }
        let pdf = match pdf::open_pdf(first.source.bytes.clone(), password) {
            Ok(pdf) => pdf,
            Err(err) => {
                if !reply(tx, &first, Err(err)) {
                    return;
                }
                continue;
            }
        };
        // The cache borrows `pdf`, so it lives for this document only and is dropped on switch.
        let cache = RenderCache::new();
        let doc = first.doc;
        let mut job = Some(first);
        while let Some(current) = job.take() {
            if current.doc != doc {
                queue.push_front(current);
                break;
            }
            let dpi = capped_dpi(&pdf, current.page, current.dpi);
            let result = pdf::render_page(&pdf, &cache, current.page, dpi);
            if !reply(tx, &current, result) {
                return;
            }
            job = next_job(rx, &mut queue);
        }
    }
}

/// The next job: blocks while idle and drops queued jobs older than the newest generation.
fn next_job(rx: &Receiver<Job>, queue: &mut VecDeque<Job>) -> Option<Job> {
    if queue.is_empty() {
        queue.push_back(rx.recv().ok()?);
    }
    queue.extend(rx.try_iter());
    let newest = queue.iter().map(|job| job.generation).max()?;
    queue.retain(|job| job.generation == newest);
    queue.pop_front()
}

fn reply(tx: &Sender<Done>, job: &Job, result: anyhow::Result<RenderedPage>) -> bool {
    tx.send(Done {
        generation: job.generation,
        key: (job.doc, job.page, job.dpi.to_bits()),
        result: result.map(Arc::new).map_err(|err| format!("{err:#}")),
    })
    .is_ok()
}

/// The zoomed dpi, lowered so one page stays within the decoded-pixel budget.
fn capped_dpi(pdf: &Pdf, page: usize, dpi: f32) -> f32 {
    let Some((w, h)) = pdf.pages().get(page).map(|p| p.render_dimensions()) else {
        return dpi;
    };
    let budget = (MAX_DECODED_RGBA_BYTES as f32 / 4.0 / (w * h)).sqrt();
    let edge = MAX_IMAGE_DIM as f32 / w.max(h);
    // 1% headroom for the pixel rounding in `render_page`.
    dpi.min(72.0 * budget.min(edge) * 0.99)
}

/// Page RGBA by [`Key`], least recently used first, within a byte budget.
pub struct PageCache {
    entries: VecDeque<(Key, Arc<RenderedPage>)>,
    bytes: usize,
    limit: usize,
}

impl PageCache {
    pub fn new(limit: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            bytes: 0,
            limit,
        }
    }

    pub fn contains(&self, key: Key) -> bool {
        self.entries.iter().any(|(k, _)| *k == key)
    }

    pub fn get(&mut self, key: Key) -> Option<Arc<RenderedPage>> {
        let i = self.entries.iter().position(|(k, _)| *k == key)?;
        let entry = self.entries.remove(i)?;
        let page = entry.1.clone();
        self.entries.push_back(entry);
        Some(page)
    }

    /// Adds a page, evicting the least recently used; a page larger than the budget is skipped.
    pub fn insert(&mut self, key: Key, page: Arc<RenderedPage>) {
        let size = page.rgba.len();
        if size > self.limit || self.contains(key) {
            return;
        }
        while self.bytes + size > self.limit
            && let Some((_, old)) = self.entries.pop_front()
        {
            self.bytes -= old.rgba.len();
        }
        self.bytes += size;
        self.entries.push_back((key, page));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(bytes: usize) -> Arc<RenderedPage> {
        Arc::new(RenderedPage {
            width: 1,
            height: 1,
            rgba: vec![0; bytes],
        })
    }

    #[test]
    fn lru_evicts_oldest_and_skips_oversized_pages() {
        let mut cache = PageCache::new(100);
        cache.insert((1, 0, 0), page(40));
        cache.insert((1, 1, 0), page(40));
        assert!(cache.get((1, 0, 0)).is_some(), "touch page 0");
        cache.insert((1, 2, 0), page(40));
        assert!(
            !cache.contains((1, 1, 0)),
            "least recently used page 1 is evicted"
        );
        assert!(cache.contains((1, 0, 0)) && cache.contains((1, 2, 0)));
        assert_eq!(cache.bytes, 80);
        cache.insert((1, 3, 0), page(101));
        assert!(!cache.contains((1, 3, 0)));
        assert_eq!(cache.bytes, 80, "an oversized page evicts nothing");
    }
}
