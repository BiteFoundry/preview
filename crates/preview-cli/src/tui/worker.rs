//! Background page rendering: one thread, a generation counter and a page RGBA LRU.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};

#[cfg(feature = "pixel-html")]
use preview_core::html_pixel::{HtmlEngine, HtmlViewport};
use preview_core::image_svg::{MAX_DECODED_RGBA_BYTES, MAX_IMAGE_DIM};
use preview_core::pdf::{self, Pdf, RenderCache};
use preview_core::{FileKind, RenderedPage, Source};

/// Page RGBA kept for paging back and forth (PDF/SVG/image only; HTML is not stored here).
pub const CACHE_BYTES: usize = 64 << 20;

/// Pixel HTML/Markdown render request key.
#[cfg(feature = "pixel-html")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HtmlKey {
    pub doc: u64,
    pub width: u32,
    pub height: u32,
    pub zoom_pct: u16,
    pub scroll_y: u32,
    pub dark: bool,
    pub bg: [u8; 3],
}

#[cfg(feature = "pixel-html")]
impl HtmlKey {
    /// True when two requests differ at most in `scroll_y`.
    pub fn same_frame_except_scroll(self, other: Self) -> bool {
        self.doc == other.doc
            && self.width == other.width
            && self.height == other.height
            && self.zoom_pct == other.zoom_pct
            && self.dark == other.dark
            && self.bg == other.bg
    }

    pub fn viewport(self) -> HtmlViewport {
        HtmlViewport {
            width: self.width,
            height: self.height,
            scale: f32::from(self.zoom_pct) / 100.0,
            dark: self.dark,
            bg: self.bg,
        }
    }
}

/// Document height and clamped scroll offset returned alongside a rendered HTML/Markdown frame.
#[cfg(feature = "pixel-html")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HtmlMetrics {
    pub content_height: u32,
    pub applied_scroll_y: u32,
}

/// Render request key carried end-to-end between the UI and worker thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Page {
        doc: u64,
        page: usize,
        dpi_bits: u32,
    },
    #[cfg(feature = "pixel-html")]
    Html(HtmlKey),
}

impl Key {
    pub fn page(doc: u64, page: usize, dpi: f32) -> Self {
        Self::Page {
            doc,
            page,
            dpi_bits: dpi.to_bits(),
        }
    }
}

/// Completed render payload returned to the UI.
#[derive(Clone)]
pub struct RenderOutput {
    pub page: Arc<RenderedPage>,
    #[cfg(feature = "pixel-html")]
    pub html: Option<HtmlMetrics>,
}

impl RenderOutput {
    fn from_page(page: Arc<RenderedPage>) -> Self {
        Self {
            page,
            #[cfg(feature = "pixel-html")]
            html: None,
        }
    }
}

struct Job {
    generation: u64,
    key: Key,
    source: Source,
}

struct Done {
    generation: u64,
    key: Key,
    result: Result<RenderOutput, String>,
}

/// UI-side handle: queues renders and collects their results.
pub struct Renderer {
    jobs: Sender<Job>,
    done: Receiver<Done>,
    generation: u64,
    /// The page the UI is waiting for.
    wanted: Option<Key>,
    /// The latest result for `wanted`, kept even when it is too large for the cache (or HTML).
    current: Option<(Key, Result<RenderOutput, String>)>,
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

    /// The rendered output for `key` once available; queues it (dropping older requests) otherwise.
    /// The first time a PDF/page is shown its neighbours are prefetched, unless it was too large to
    /// cache. HTML/Markdown frames are neither cached in [`PageCache`] nor prefetched.
    pub fn page(
        &mut self,
        source: &Source,
        key: Key,
        pages: usize,
    ) -> Option<Result<RenderOutput, String>> {
        let hit = match &self.current {
            Some((k, result)) if *k == key => Some(result.clone()),
            _ if matches!(key, Key::Page { .. }) => {
                self.cache.get(key).map(|p| Ok(RenderOutput::from_page(p)))
            }
            _ => None,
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
        if let Key::Page {
            doc,
            page,
            dpi_bits,
        } = key
            && self.prefetched != Some(key)
        {
            self.prefetched = Some(key);
            self.generation += 1;
            if hit.as_ref().is_ok_and(|o| o.page.rgba.len() <= CACHE_BYTES) {
                for near in [page + 1, page.wrapping_sub(1)] {
                    let near_key = Key::Page {
                        doc,
                        page: near,
                        dpi_bits,
                    };
                    if near < pages && !self.cache.contains(near_key) {
                        self.send(source, near_key);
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
            if matches!(done.key, Key::Page { .. })
                && let Ok(out) = &done.result
            {
                self.cache.insert(done.key, out.page.clone());
            }
            if self.wanted == Some(done.key) {
                self.wanted = None;
                self.current = Some((done.key, done.result));
                arrived = true;
            }
        }
        arrived
    }

    fn send(&self, source: &Source, key: Key) {
        let _ = self.jobs.send(Job {
            generation: self.generation,
            key,
            source: source.clone(),
        });
    }
}

fn work(rx: &Receiver<Job>, tx: &Sender<Done>, password: &str) {
    let mut queue = VecDeque::new();
    #[cfg(feature = "pixel-html")]
    let mut cached_html: Option<(u64, bool, HtmlEngine)> = None;
    while let Some(first) = next_job(rx, &mut queue) {
        match first.key {
            #[cfg(feature = "pixel-html")]
            Key::Html(hk) => {
                let viewport = hk.viewport();
                let result = (|| -> anyhow::Result<RenderOutput> {
                    let reuse = cached_html
                        .as_ref()
                        .is_some_and(|(doc, dark, _)| *doc == hk.doc && *dark == hk.dark);
                    if !reuse {
                        cached_html = None;
                        let engine = HtmlEngine::open(&first.source, viewport)?;
                        cached_html = Some((hk.doc, hk.dark, engine));
                    }
                    let (_, _, engine) = cached_html.as_mut().expect("engine initialized");
                    let rendered = engine.render_at(viewport, hk.scroll_y, true)?;
                    Ok(RenderOutput {
                        page: Arc::new(rendered.page),
                        html: Some(HtmlMetrics {
                            content_height: rendered.content_height,
                            applied_scroll_y: rendered.applied_scroll_y,
                        }),
                    })
                })();
                if !reply(tx, &first, result) {
                    return;
                }
                continue;
            }
            Key::Page {
                doc,
                page,
                dpi_bits,
            } => {
                #[cfg(feature = "pixel-html")]
                {
                    cached_html = None;
                }
                if first.source.kind != FileKind::Pdf {
                    let result = first
                        .source
                        .render(page, f32::from_bits(dpi_bits), password)
                        .map(|p| RenderOutput::from_page(Arc::new(p)));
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
                let mut job = Some(first);
                while let Some(current) = job.take() {
                    let (cur_doc, cur_page, cur_dpi) = match current.key {
                        Key::Page {
                            doc,
                            page,
                            dpi_bits,
                        } => (doc, page, dpi_bits),
                        #[cfg(feature = "pixel-html")]
                        Key::Html(_) => {
                            queue.push_front(current);
                            break;
                        }
                    };
                    if cur_doc != doc {
                        queue.push_front(current);
                        break;
                    }
                    let dpi = capped_dpi(&pdf, cur_page, f32::from_bits(cur_dpi));
                    let result = pdf::render_page(&pdf, &cache, cur_page, dpi)
                        .map(|p| RenderOutput::from_page(Arc::new(p)));
                    if !reply(tx, &current, result) {
                        return;
                    }
                    job = next_job(rx, &mut queue);
                }
            }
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

fn reply(tx: &Sender<Done>, job: &Job, result: anyhow::Result<RenderOutput>) -> bool {
    tx.send(Done {
        generation: job.generation,
        key: job.key,
        result: result.map_err(|err| format!("{err:#}")),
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
        let k = |p| Key::Page {
            doc: 1,
            page: p,
            dpi_bits: 0,
        };
        let mut cache = PageCache::new(100);
        cache.insert(k(0), page(40));
        cache.insert(k(1), page(40));
        assert!(cache.get(k(0)).is_some(), "touch page 0");
        cache.insert(k(2), page(40));
        assert!(
            !cache.contains(k(1)),
            "least recently used page 1 is evicted"
        );
        assert!(cache.contains(k(0)) && cache.contains(k(2)));
        assert_eq!(cache.bytes, 80);
        cache.insert(k(3), page(101));
        assert!(!cache.contains(k(3)));
        assert_eq!(cache.bytes, 80, "an oversized page evicts nothing");
    }

    #[cfg(feature = "pixel-html")]
    #[test]
    fn html_frames_skip_page_cache_and_rerender_on_bg_change() {
        let mut renderer = Renderer::new(String::new());
        let src = Source::new(
            Some("a.html".into()),
            b"<html><body style=\"margin:0;background:transparent\"></body></html>".to_vec(),
            None,
        );
        let run = |renderer: &mut Renderer, bg: [u8; 3]| {
            let key = Key::Html(HtmlKey {
                doc: 1,
                width: 32,
                height: 32,
                zoom_pct: 100,
                scroll_y: 0,
                dark: true,
                bg,
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            loop {
                if let Some(res) = renderer.page(&src, key, 1) {
                    return (key, res.unwrap());
                }
                assert!(std::time::Instant::now() < deadline, "render timed out");
                renderer.poll();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        let (k1, r1) = run(&mut renderer, [10, 20, 30]);
        assert!(!renderer.cache.contains(k1));
        assert_eq!(&r1.page.rgba[0..4], &[10, 20, 30, 255]);
        let (k2, r2) = run(&mut renderer, [40, 50, 60]);
        assert!(!renderer.cache.contains(k2));
        assert_eq!(&r2.page.rgba[0..4], &[40, 50, 60, 255]);
    }
}
