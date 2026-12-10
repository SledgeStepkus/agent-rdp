//! The picture's changed parts as JPEG (the `frame` request).
//!
//! A screenshot is the whole desktop, encoded again for every client that asks - a megabyte of
//! PNG ten times a second for a viewer that follows the screen, although the RDP server said
//! exactly which rectangle each of its updates touched. This module keeps that knowledge: the
//! picture is laid out in tiles of `TILE` pixels, and every tile remembers the generation of
//! the picture it last changed in. A client names the generation it has drawn and gets the
//! tiles that changed since, merged into rectangles and encoded as JPEG straight from the
//! picture's RGBA - no PNG, no base64, nothing for an unchanged screen.
//!
//! The tiles' edges are multiples of 16, so a rectangle's JPEG blocks fall on the same grid as
//! the whole picture's: a rectangle drawn over an older picture shows no seam.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use agent_rdp_protocol::FrameRect;
use ironrdp_pdu::geometry::InclusiveRectangle;
use parking_lot::RwLock;

/// Edge of a tile in pixels.
pub const TILE: u16 = 64;

/// More changed rectangles than this are sent as the whole picture.
const MAX_RECTS: usize = 24;

/// The whole picture is encoded in up to this many bands at once.
const MAX_BANDS: usize = 4;

/// A band of the whole picture has at least this many pixels.
const BAND_MIN_PIXELS: usize = 400_000;

/// A rectangle of the picture in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

/// Which tile of the picture changed in which generation.
pub struct DirtyMap {
    width: u16,
    height: u16,
    cols: usize,
    rows: usize,
    gens: Vec<u64>,
    generation: u64,
    epoch: u64,
    /// The picture got another size: with the next change every tile counts as changed.
    resized: bool,
}

impl DirtyMap {
    pub fn new(width: u16, height: u16) -> Self {
        let cols = usize::from(width).div_ceil(usize::from(TILE));
        let rows = usize::from(height).div_ceil(usize::from(TILE));
        // Below 2^53, so the number survives a JSON parser that reads it as a double.
        let epoch = ((uuid::Uuid::new_v4().as_u128() as u64) >> 12) | 1;
        Self { width, height, cols, rows, gens: vec![1; cols * rows], generation: 1, epoch, resized: false }
    }

    /// The picture's current generation; the first one is 1.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Tells this connection's generations from another connection's.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Follows the picture's size (the graphics pipeline can reset it).
    pub fn fit(&mut self, width: u16, height: u16) {
        if width == self.width && height == self.height {
            return;
        }
        self.width = width;
        self.height = height;
        self.cols = usize::from(width).div_ceil(usize::from(TILE));
        self.rows = usize::from(height).div_ceil(usize::from(TILE));
        self.gens = vec![self.generation; self.cols * self.rows];
        self.resized = true;
    }

    /// Notes the regions one update changed. Returns the new generation, None when nothing changed.
    pub fn mark(&mut self, regions: &[InclusiveRectangle]) -> Option<u64> {
        if regions.is_empty() && !self.resized {
            return None;
        }
        self.generation += 1;
        if self.resized {
            self.resized = false;
            self.gens.fill(self.generation);
        }
        if self.cols == 0 || self.rows == 0 {
            return Some(self.generation);
        }
        for r in regions {
            let c0 = usize::from(r.left / TILE).min(self.cols - 1);
            let c1 = usize::from(r.right / TILE).min(self.cols - 1);
            let r0 = usize::from(r.top / TILE).min(self.rows - 1);
            let r1 = usize::from(r.bottom / TILE).min(self.rows - 1);
            if r.left > r.right || r.top > r.bottom {
                continue;
            }
            for row in r0..=r1 {
                self.gens[row * self.cols + c0..=row * self.cols + c1].fill(self.generation);
            }
        }
        Some(self.generation)
    }

    /// The tiles changed after `since`, merged into rectangles: runs of tiles in a row, and
    /// equal runs of rows below each other. Also the number of changed tiles.
    pub fn changed_since(&self, since: u64) -> (Vec<Rect>, usize) {
        let mut rects = Vec::new();
        let mut tiles = 0;
        // runs still open from the rows above: (first column, end column, first row)
        let mut open: Vec<(usize, usize, usize)> = Vec::new();
        for row in 0..=self.rows {
            let mut runs: Vec<(usize, usize)> = Vec::new();
            if row < self.rows {
                let line = &self.gens[row * self.cols..(row + 1) * self.cols];
                let mut c = 0;
                while c < self.cols {
                    if line[c] > since {
                        let start = c;
                        while c < self.cols && line[c] > since {
                            c += 1;
                        }
                        tiles += c - start;
                        runs.push((start, c));
                    } else {
                        c += 1;
                    }
                }
            }
            let mut still = Vec::with_capacity(runs.len());
            for &(c0, c1, r0) in &open {
                if runs.contains(&(c0, c1)) {
                    still.push((c0, c1, r0));
                } else {
                    rects.push(self.tile_rect(c0, c1, r0, row));
                }
            }
            for &(c0, c1) in &runs {
                if !open.iter().any(|&(o0, o1, _)| o0 == c0 && o1 == c1) {
                    still.push((c0, c1, row));
                }
            }
            open = still;
        }
        (rects, tiles)
    }

    fn tile_rect(&self, c0: usize, c1: usize, r0: usize, r1: usize) -> Rect {
        let x = (c0 * usize::from(TILE)) as u16;
        let y = (r0 * usize::from(TILE)) as u16;
        let right = (c1 * usize::from(TILE)).min(usize::from(self.width)) as u16;
        let bottom = (r1 * usize::from(TILE)).min(usize::from(self.height)) as u16;
        Rect { x, y, width: right - x, height: bottom - y }
    }

    fn tile_count(&self) -> usize {
        self.cols * self.rows
    }
}

/// Counters of the RDP connection, written by its frame processor.
#[derive(Default)]
pub struct LinkCounters {
    rx_bytes: AtomicU64,
    rx_pdus: AtomicU64,
    updates: AtomicU64,
}

impl LinkCounters {
    pub fn received(&self, bytes: usize) {
        self.rx_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
        self.rx_pdus.fetch_add(1, Ordering::Relaxed);
    }

    pub fn updated(&self, regions: usize) {
        if regions > 0 {
            self.updates.fetch_add(regions as u64, Ordering::Relaxed);
        }
    }

    pub fn rx_bytes(&self) -> u64 {
        self.rx_bytes.load(Ordering::Relaxed)
    }

    pub fn rx_pdus(&self) -> u64 {
        self.rx_pdus.load(Ordering::Relaxed)
    }

    pub fn updates(&self) -> u64 {
        self.updates.load(Ordering::Relaxed)
    }
}

/// What a frame is made from: the picture as RGBA (4 bytes a pixel, rows top down) and its changes.
pub trait Picture {
    /// (width, height, RGBA)
    fn image(&self) -> (u16, u16, &[u8]);
    fn dirty(&self) -> &DirtyMap;
}

/// The changed parts of the picture at one moment, copied out of it and not yet encoded.
pub struct Capture {
    pub epoch: u64,
    pub generation: u64,
    pub width: u16,
    pub height: u16,
    pub parts: Vec<(Rect, Vec<u8>)>,
}

/// Copies what changed after `since` out of the picture. A client of another epoch, one that
/// has nothing (`since` 0) and a change of most of the screen get the whole picture, cut into
/// bands that are encoded side by side. With `full` any change is answered with the whole
/// picture in one piece - a screenshot that costs nothing while the screen stands still.
pub fn capture<P: Picture>(picture: &P, since: u64, epoch: u64, full: bool) -> Capture {
    let dirty = picture.dirty();
    let (width, height, data) = picture.image();
    let since = if epoch == dirty.epoch() { since } else { 0 };
    let mut out = Capture { epoch: dirty.epoch(), generation: dirty.generation(), width, height, parts: Vec::new() };
    let stride = usize::from(width) * 4;
    if since >= dirty.generation() || width == 0 || height == 0 || data.len() < stride * usize::from(height) {
        return out;
    }
    let (mut rects, tiles) = dirty.changed_since(since);
    if rects.is_empty() {
        return out;
    }
    if full {
        rects = vec![Rect { x: 0, y: 0, width, height }];
    } else if since == 0 || tiles * 2 > dirty.tile_count() || rects.len() > MAX_RECTS {
        rects = bands(width, height);
    }
    for rect in rects {
        let row = usize::from(rect.width) * 4;
        let mut pixels = Vec::with_capacity(row * usize::from(rect.height));
        for y in usize::from(rect.y)..usize::from(rect.y) + usize::from(rect.height) {
            let start = y * stride + usize::from(rect.x) * 4;
            pixels.extend_from_slice(&data[start..start + row]);
        }
        out.parts.push((rect, pixels));
    }
    out
}

/// The whole picture as bands of whole tile rows.
fn bands(width: u16, height: u16) -> Vec<Rect> {
    let pixels = usize::from(width) * usize::from(height);
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let count = (pixels / BAND_MIN_PIXELS).clamp(1, MAX_BANDS.min(cores));
    let tile = usize::from(TILE);
    let band = (usize::from(height).div_ceil(count)).div_ceil(tile) * tile;
    let mut out = Vec::new();
    let mut y = 0;
    while y < usize::from(height) {
        let h = band.min(usize::from(height) - y);
        out.push(Rect { x: 0, y: y as u16, width, height: h as u16 });
        y += h;
    }
    out
}

/// One part as JPEG (4:2:0, like the picture was sent before).
pub fn jpeg(rgba: &[u8], width: u16, height: u16, quality: u8) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(rgba.len() / 16 + 1024);
    let mut encoder = jpeg_encoder::Encoder::new(&mut out, quality.clamp(1, 100));
    encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::F_2_2);
    encoder
        .encode(rgba, width, height, jpeg_encoder::ColorType::Rgba)
        .map_err(|e| format!("JPEG encoding failed: {e}"))?;
    Ok(out)
}

/// Encodes the parts of a capture: the rectangles as the response names them, and their JPEGs
/// one after the other. Several parts are encoded on several threads.
pub fn encode(parts: Vec<(Rect, Vec<u8>)>, quality: u8) -> Result<(Vec<FrameRect>, Vec<u8>), String> {
    let one = |(rect, pixels): &(Rect, Vec<u8>)| jpeg(pixels, rect.width, rect.height, quality);
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let threads = parts.len().min(MAX_BANDS).min(cores);
    let encoded: Vec<Result<Vec<u8>, String>> = if threads <= 1 {
        parts.iter().map(one).collect()
    } else {
        let mut slots: Vec<Option<Result<Vec<u8>, String>>> = (0..parts.len()).map(|_| None).collect();
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..threads)
                .map(|t| {
                    let parts = &parts;
                    scope.spawn(move || {
                        (t..parts.len()).step_by(threads).map(|i| (i, one(&parts[i]))).collect::<Vec<_>>()
                    })
                })
                .collect();
            for handle in handles {
                match handle.join() {
                    Ok(done) => {
                        for (i, r) in done {
                            slots[i] = Some(r);
                        }
                    }
                    Err(_) => {}
                }
            }
        });
        slots.into_iter().map(|s| s.unwrap_or_else(|| Err("JPEG encoding failed".to_string()))).collect()
    };
    let mut rects = Vec::with_capacity(parts.len());
    let mut bytes = Vec::new();
    for ((rect, _), data) in parts.iter().zip(encoded) {
        let data = data?;
        rects.push(FrameRect { x: rect.x, y: rect.y, width: rect.width, height: rect.height, bytes: data.len() as u32 });
        bytes.extend_from_slice(&data);
    }
    Ok((rects, bytes))
}

/// The picture of a session and the signal of its changes - kept by a `frame` request while it
/// waits, without holding the session.
pub struct FrameSource<P> {
    picture: Arc<RwLock<P>>,
    changed: tokio::sync::watch::Receiver<u64>,
}

impl<P: Picture> FrameSource<P> {
    pub fn new(picture: Arc<RwLock<P>>, changed: tokio::sync::watch::Receiver<u64>) -> Self {
        Self { picture, changed }
    }

    /// Returns once the picture is past generation `since` of `epoch`, or after `wait`.
    pub async fn wait(&mut self, since: u64, epoch: u64, wait: Duration) {
        let ahead = {
            let picture = self.picture.read();
            let dirty = picture.dirty();
            dirty.epoch() != epoch || dirty.generation() > since
        };
        if ahead || wait.is_zero() {
            return;
        }
        // An error is the end of the connection: the answer then says what the picture was.
        let _ = tokio::time::timeout(wait, self.changed.wait_for(|generation| *generation > since)).await;
    }

    /// Copies what changed out of the picture (see `capture`).
    pub fn capture(&self, since: u64, epoch: u64, full: bool) -> Capture {
        capture(&*self.picture.read(), since, epoch, full)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        width: u16,
        height: u16,
        data: Vec<u8>,
        dirty: DirtyMap,
    }

    impl Fake {
        fn new(width: u16, height: u16) -> Self {
            let data = (0..usize::from(width) * usize::from(height) * 4).map(|i| (i % 251) as u8).collect();
            Self { width, height, data, dirty: DirtyMap::new(width, height) }
        }
    }

    impl Picture for Fake {
        fn image(&self) -> (u16, u16, &[u8]) {
            (self.width, self.height, &self.data)
        }

        fn dirty(&self) -> &DirtyMap {
            &self.dirty
        }
    }

    fn region(left: u16, top: u16, right: u16, bottom: u16) -> InclusiveRectangle {
        InclusiveRectangle { left, top, right, bottom }
    }

    #[test]
    fn nothing_changed_is_no_generation_and_no_rectangle() {
        let mut map = DirtyMap::new(1280, 800);
        assert_eq!(map.generation(), 1);
        assert_eq!(map.mark(&[]), None);
        assert_eq!(map.changed_since(1), (vec![], 0));
    }

    #[test]
    fn a_new_client_gets_every_tile() {
        let map = DirtyMap::new(1280, 800);
        let (rects, tiles) = map.changed_since(0);
        assert_eq!(rects, vec![Rect { x: 0, y: 0, width: 1280, height: 800 }]);
        assert_eq!(tiles, 20 * 13);
    }

    #[test]
    fn an_update_marks_the_tiles_it_touches() {
        let mut map = DirtyMap::new(1280, 800);
        assert_eq!(map.mark(&[region(70, 10, 130, 20)]), Some(2));
        let (rects, tiles) = map.changed_since(1);
        assert_eq!(rects, vec![Rect { x: 64, y: 0, width: 128, height: 64 }]);
        assert_eq!(tiles, 2);
        assert_eq!(map.changed_since(2), (vec![], 0));
    }

    #[test]
    fn equal_runs_below_each_other_become_one_rectangle() {
        let mut map = DirtyMap::new(1280, 800);
        map.mark(&[region(0, 0, 255, 191)]);
        map.mark(&[region(640, 64, 700, 100)]);
        let (rects, tiles) = map.changed_since(1);
        assert_eq!(tiles, 4 * 3 + 1);
        assert!(rects.contains(&Rect { x: 0, y: 0, width: 256, height: 192 }));
        assert!(rects.contains(&Rect { x: 640, y: 64, width: 64, height: 64 }));
        assert_eq!(rects.len(), 2);
        // a client that has the first update gets only the second
        assert_eq!(map.changed_since(2).0, vec![Rect { x: 640, y: 64, width: 64, height: 64 }]);
    }

    #[test]
    fn the_last_tiles_end_at_the_picture() {
        let mut map = DirtyMap::new(1000, 700);
        map.mark(&[region(990, 690, 999, 699)]);
        assert_eq!(map.changed_since(1).0, vec![Rect { x: 960, y: 640, width: 40, height: 60 }]);
        // a region past the picture is clipped, not a panic
        map.mark(&[region(990, 690, 5000, 5000)]);
        assert_eq!(map.changed_since(2).0, vec![Rect { x: 960, y: 640, width: 40, height: 60 }]);
    }

    #[test]
    fn another_size_changes_everything() {
        let mut map = DirtyMap::new(1280, 800);
        map.mark(&[region(0, 0, 10, 10)]);
        map.fit(1920, 1080);
        assert_eq!(map.mark(&[]), Some(3));
        assert_eq!(map.changed_since(2).0, vec![Rect { x: 0, y: 0, width: 1920, height: 1080 }]);
    }

    #[test]
    fn a_capture_copies_the_changed_pixels() {
        let mut fake = Fake::new(320, 200);
        fake.dirty.mark(&[region(64, 64, 100, 100)]);
        let epoch = fake.dirty.epoch();
        let got = capture(&fake, 1, epoch, false);
        assert_eq!((got.generation, got.width, got.height), (2, 320, 200));
        assert_eq!(got.parts.len(), 1);
        let (rect, pixels) = &got.parts[0];
        assert_eq!(*rect, Rect { x: 64, y: 64, width: 64, height: 64 });
        assert_eq!(pixels.len(), 64 * 64 * 4);
        let first = (64 * 320 + 64) * 4;
        assert_eq!(pixels[..8], fake.data[first..first + 8]);
        // up to date: nothing
        assert!(capture(&fake, 2, epoch, false).parts.is_empty());
    }

    #[test]
    fn another_epoch_or_full_gets_the_whole_picture() {
        let mut fake = Fake::new(320, 200);
        fake.dirty.mark(&[region(0, 0, 10, 10)]);
        let epoch = fake.dirty.epoch();
        let whole = Rect { x: 0, y: 0, width: 320, height: 200 };
        assert_eq!(capture(&fake, 1, epoch + 2, false).parts[0].0, whole);
        assert_eq!(capture(&fake, 1, epoch, true).parts[0].0, whole);
        assert_eq!(capture(&fake, 0, epoch, false).parts[0].0, whole);
        // full, but nothing changed: nothing
        assert!(capture(&fake, 2, epoch, true).parts.is_empty());
        // full is one piece however big the picture, a new client's whole picture comes in bands
        let big = Fake::new(1920, 1080);
        assert_eq!(capture(&big, 0, big.dirty.epoch(), true).parts.len(), 1);
        assert_eq!(capture(&big, 0, big.dirty.epoch(), false).parts.len(), bands(1920, 1080).len());
    }

    #[test]
    fn a_big_picture_is_cut_into_bands_of_whole_tiles() {
        let cut = bands(1920, 1080);
        assert!(!cut.is_empty() && cut.len() <= MAX_BANDS);
        assert_eq!(cut.iter().map(|r| usize::from(r.height)).sum::<usize>(), 1080);
        assert!(cut.iter().all(|r| r.x == 0 && r.width == 1920 && r.y % TILE == 0));
        assert_eq!(bands(640, 480).len(), 1);
    }

    #[test]
    fn the_parts_come_back_as_jpeg_in_order() {
        let mut fake = Fake::new(640, 256);
        fake.dirty.mark(&[region(0, 0, 63, 63), region(256, 128, 300, 140)]);
        let got = capture(&fake, 1, fake.dirty.epoch(), false);
        assert_eq!(got.parts.len(), 2);
        let (rects, bytes) = encode(got.parts, 80).unwrap();
        assert_eq!(rects.len(), 2);
        assert_eq!(rects.iter().map(|r| r.bytes as usize).sum::<usize>(), bytes.len());
        let mut at = 0;
        for r in &rects {
            // every picture starts with the JPEG marker and ends with its end marker
            assert_eq!(bytes[at..at + 2], [0xFF, 0xD8]);
            at += r.bytes as usize;
            assert_eq!(bytes[at - 2..at], [0xFF, 0xD9]);
        }
    }

    #[tokio::test]
    async fn a_waiting_request_wakes_with_the_change() {
        let fake = Fake::new(320, 200);
        let epoch = fake.dirty.epoch();
        let picture = Arc::new(RwLock::new(fake));
        let (tx, rx) = tokio::sync::watch::channel(1u64);
        let mut source = FrameSource::new(Arc::clone(&picture), rx);

        // nothing changes: the wait runs out, and there is nothing to send
        let t0 = std::time::Instant::now();
        source.wait(1, epoch, Duration::from_millis(60)).await;
        assert!(t0.elapsed() >= Duration::from_millis(50));
        assert!(source.capture(1, epoch, false).parts.is_empty());

        // a change ends the wait at once
        let writer = Arc::clone(&picture);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let generation = writer.write().dirty.mark(&[region(0, 0, 5, 5)]).unwrap();
            let _ = tx.send(generation);
        });
        let t0 = std::time::Instant::now();
        source.wait(1, epoch, Duration::from_secs(5)).await;
        assert!(t0.elapsed() < Duration::from_secs(2));
        assert_eq!(source.capture(1, epoch, false).parts.len(), 1);

        // a client that is behind does not wait at all
        let t0 = std::time::Instant::now();
        source.wait(0, epoch, Duration::from_secs(5)).await;
        assert!(t0.elapsed() < Duration::from_millis(500));
    }
}
