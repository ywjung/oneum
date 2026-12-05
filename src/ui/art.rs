//! Cover art textures. Decoding happens on a worker thread; the UI only uploads pixels.
//!
//! What waits on either side of the worker is kept small on purpose. A request is for
//! a cover that is on screen now: it is dropped when its row has scrolled away before
//! its turn, and what came on screen last is served first, so that a fast scroll
//! through thousands of albums does not leave the rows in view at the end of a long
//! line. A decoded cover waits for the next frame in a place that holds only a few:
//! while no frame is drawn (the window is hidden; a phone's screen is off and the app
//! plays on in the background) the worker waits with them, instead of filling memory
//! with pictures that nobody sees.
use crate::library::{ArtImage, Library};
use eframe::egui::{self, Rect, Vec2, pos2, vec2};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

/// The most requests that wait for the worker; beyond it the oldest gives way (and is
/// made again if its row is still seen). More than any screen shows at once: what is
/// not on screen any more is dropped every frame anyway, this bounds a single frame
/// that asks for more.
const REQUESTS_KEPT: usize = 512;
/// How many decoded covers wait for the next frame. With these and the one in its
/// hands the worker stops until a frame takes them: a few megabytes at the most.
const RESULTS_HELD: usize = 4;

/// How large a cover is wanted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArtSize {
    /// For a row of a list, and for the cells of the album grid on a desk.
    Thumb,
    /// For a cell of the album grid on a phone, where two cells fill the width of a
    /// screen with three pixels to the point.
    Grid,
    /// For the one cover that is looked at: the info panel, an album's page, the player.
    Large,
}

impl ArtSize {
    const ALL: [ArtSize; 3] = [ArtSize::Thumb, ArtSize::Grid, ArtSize::Large];

    /// Edge length in pixels.
    fn pixels(self) -> u32 {
        match self {
            ArtSize::Thumb => 256,
            ArtSize::Grid => 400,
            ArtSize::Large => 640,
        }
    }

    /// How many textures of this size are kept. Each is enough for what a screen shows
    /// at once and what was scrolled past a moment ago: a screen that needs more than
    /// is kept would load its covers again in every frame.
    fn kept(self) -> usize {
        match self {
            ArtSize::Thumb => 320,
            ArtSize::Grid => 48,
            ArtSize::Large => 4,
        }
    }
}

/// A cover that can be drawn: its texture, and the shape of its picture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cover {
    pub texture: egui::TextureId,
    /// Width and height of the picture in pixels. A cover is not always square (a
    /// scanned booklet, a cassette's inlay, a photograph).
    pub size: Vec2,
}

impl Cover {
    /// The part of the picture that fills a place of the size `place` without being
    /// stretched: its middle, cut to the shape of the place (what stands over is cut
    /// off on both sides alike). In the coordinates of a texture: 0 to 1 each way.
    pub fn middle_for(self, place: Vec2) -> Rect {
        let all = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        if !(self.size.x > 0.0 && self.size.y > 0.0 && place.x > 0.0 && place.y > 0.0) {
            return all;
        }
        // How many times wider the picture's shape is than the place's.
        let wider = (self.size.x / self.size.y) / (place.x / place.y);
        let part = if wider > 1.0 {
            vec2(1.0 / wider, 1.0)
        } else {
            vec2(1.0, wider)
        };
        Rect::from_center_size(all.center(), part)
    }

    /// Where in `place` the whole picture goes: as large as fits, in the middle.
    pub fn whole_in(self, place: Rect) -> Rect {
        if !(self.size.x > 0.0 && self.size.y > 0.0) {
            return place;
        }
        let scale = (place.width() / self.size.x).min(place.height() / self.size.y);
        Rect::from_center_size(place.center(), self.size * scale)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    id: String,
    size: ArtSize,
}

struct Entry {
    texture: egui::TextureHandle,
    /// The picture's width and height in pixels.
    size: Vec2,
    last_used: u64,
}

impl Entry {
    fn cover(&self) -> Cover {
        Cover {
            texture: self.texture.id(),
            size: self.size,
        }
    }
}

/// Which textures go so that no more than `cap` are kept: those that were not on screen
/// for longest. `used` says for each when it was last asked for, `frame` is the frame
/// that begins.
///
/// One that is on screen (asked for in the frame before, or in this one) never goes,
/// even above `cap`: it would be asked for again at once, loaded, and thrown out again,
/// frame after frame.
fn to_evict<K>(mut used: Vec<(u64, K)>, frame: u64, cap: usize) -> Vec<K> {
    let over = used.len().saturating_sub(cap);
    if over == 0 {
        return Vec::new();
    }
    used.retain(|(last_used, _)| last_used + 1 < frame);
    used.sort_by_key(|(last_used, _)| *last_used);
    used.into_iter().take(over).map(|(_, key)| key).collect()
}

/// The requests that wait for the worker.
#[derive(Default)]
struct Requests {
    /// The frame in which each was made, and what for, in the order they were made
    /// (frames only go up: the newest are at the back).
    waiting: VecDeque<(u64, Key)>,
    /// There is no worker (any more): nothing is taken from here.
    closed: bool,
}

impl Requests {
    /// Adds a request. When more than [`REQUESTS_KEPT`] would wait, the oldest gives
    /// way and is returned.
    fn push(&mut self, frame: u64, key: Key) -> Option<Key> {
        self.waiting.push_back((frame, key));
        if self.waiting.len() > REQUESTS_KEPT {
            self.waiting.pop_front().map(|(_, key)| key)
        } else {
            None
        }
    }

    /// The request to serve next: of those made in the latest frame, the first. What
    /// has just come on screen is so loaded before what waits from earlier frames,
    /// and a screen fills from its top.
    fn take(&mut self) -> Option<Key> {
        let newest = self.waiting.back()?.0;
        let first = self.waiting.partition_point(|(frame, _)| *frame < newest);
        self.waiting.remove(first).map(|(_, key)| key)
    }
}

/// What the cache and its worker share.
#[derive(Default)]
struct Shared {
    requests: Mutex<Requests>,
    /// Signalled when a request is added, and when the cache goes.
    wake: Condvar,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// A request that has not been answered.
struct Asked {
    /// The frame in which the cover was last asked for: it is on screen while that is
    /// this frame or the one before.
    frame: u64,
    /// [`ArtCache::changes`] when the request was made.
    changes: u64,
}

pub struct ArtCache {
    textures: HashMap<Key, Entry>,
    /// What was asked of the worker and is still wanted.
    pending: HashMap<Key, Asked>,
    /// Ids that could not be loaded; retried when the library changes.
    failed: HashSet<Key>,
    shared: Arc<Shared>,
    results: Receiver<(Key, Option<ArtImage>)>,
    frame: u64,
    /// How often the library has said that covers may be there now (see
    /// [`ArtCache::library_changed`]).
    changes: u64,
    /// How many images were made into textures so far (for verification dumps: a
    /// screen at rest must not keep loading).
    uploads: u64,
}

impl ArtCache {
    pub fn new(library: Arc<Library>, ctx: egui::Context) -> Self {
        Self::with_loader(move |id, pixels| library.load_art_rgba(id, pixels), ctx)
    }

    /// A cache whose covers are decoded by `load` (an id and the edge length wanted),
    /// on the worker thread.
    fn with_loader(
        load: impl Fn(&str, u32) -> Option<ArtImage> + Send + 'static,
        ctx: egui::Context,
    ) -> Self {
        let shared = Arc::new(Shared::default());
        let (res_tx, res_rx) = sync_channel(RESULTS_HELD);
        let spawned = std::thread::Builder::new().name("oneum-art".into()).spawn({
            let shared = Arc::clone(&shared);
            move || run_worker(&shared, &res_tx, load, &ctx)
        });
        if let Err(e) = spawned {
            tracing::error!("cannot start the artwork thread: {e}");
            // Nothing would ever answer: nothing is asked.
            lock(&shared.requests).closed = true;
        }
        Self {
            textures: HashMap::new(),
            pending: HashMap::new(),
            failed: HashSet::new(),
            shared,
            results: res_rx,
            frame: 0,
            changes: 0,
            uploads: 0,
        }
    }

    /// Call once per frame: uploads finished images and evicts old textures.
    pub fn begin_frame(&mut self, ctx: &egui::Context) {
        self.frame += 1;
        self.drop_requests_out_of_sight();
        while let Ok((key, image)) = self.results.try_recv() {
            let Some(asked) = self.pending.remove(&key) else {
                // Its row went out of sight while it was decoded: no texture is
                // made of it (it is asked for again if the row comes back).
                continue;
            };
            let valid = image.filter(|i| {
                i.width > 0
                    && i.height > 0
                    && i.rgba.len() == i.width as usize * i.height as usize * 4
            });
            match valid {
                Some(image) => {
                    let pixels = egui::ColorImage::from_rgba_unmultiplied(
                        [image.width as usize, image.height as usize],
                        &image.rgba,
                    );
                    let name = format!("art-{}-{:?}", key.id, key.size);
                    let texture = ctx.load_texture(name, pixels, egui::TextureOptions::LINEAR);
                    self.uploads += 1;
                    self.textures.insert(
                        key,
                        Entry {
                            texture,
                            size: vec2(image.width as f32, image.height as f32),
                            last_used: self.frame,
                        },
                    );
                }
                // "No picture" is what is known of the cover only if the library has
                // not said since the request that covers were made: the attempt
                // itself has a missing cover made, and that can be done before this
                // answer is taken. The cover is then simply asked for again.
                None if asked.changes == self.changes => {
                    self.failed.insert(key);
                }
                None => {}
            }
        }
        for size in ArtSize::ALL {
            // (While no more are held than are kept, nothing goes: the usual frame,
            // in which the keys are not copied out to find that.)
            let held = self.textures.keys().filter(|k| k.size == size).count();
            if held <= size.kept() {
                continue;
            }
            let used: Vec<(u64, Key)> = self
                .textures
                .iter()
                .filter(|(k, _)| k.size == size)
                .map(|(k, e)| (e.last_used, k.clone()))
                .collect();
            for key in to_evict(used, self.frame, size.kept()) {
                self.textures.remove(&key);
            }
        }
    }

    /// Forgets the requests for covers that were not asked for in the frame before
    /// this one: their rows are not on screen any more. What the worker has not
    /// begun is not decoded at all.
    fn drop_requests_out_of_sight(&mut self) {
        let (frame, before) = (self.frame, self.pending.len());
        self.pending.retain(|_, asked| asked.frame + 1 >= frame);
        if self.pending.len() == before {
            return;
        }
        let pending = &self.pending;
        lock(&self.shared.requests)
            .waiting
            .retain(|(_, key)| pending.contains_key(key));
    }

    /// Textures held, images being loaded, and images loaded so far.
    pub fn counts(&self) -> (usize, usize, u64) {
        (self.textures.len(), self.pending.len(), self.uploads)
    }

    /// Forget failures so missing images are retried (the library may have regenerated them).
    pub fn library_changed(&mut self) {
        self.failed.clear();
        self.changes += 1;
    }

    /// Cover for `art_id`, requesting it in the background when not loaded yet.
    pub fn get(&mut self, art_id: Option<&str>, large: bool) -> Option<Cover> {
        let size = if large {
            ArtSize::Large
        } else {
            ArtSize::Thumb
        };
        self.get_sized(art_id, size)
    }

    /// Cover for `art_id` in `size`, requesting it in the background when not loaded
    /// yet. Until it is there, the cover in another size is shown if that is loaded.
    pub fn get_sized(&mut self, art_id: Option<&str>, size: ArtSize) -> Option<Cover> {
        let key = Key {
            id: art_id?.to_string(),
            size,
        };
        if let Some(entry) = self.textures.get_mut(&key) {
            entry.last_used = self.frame;
            return Some(entry.cover());
        }
        self.ask(&key);
        let frame = self.frame;
        ArtSize::ALL
            .into_iter()
            .filter(|other| *other != size)
            .find_map(|other| {
                let stand_in = Key {
                    id: key.id.clone(),
                    size: other,
                };
                let entry = self.textures.get_mut(&stand_in)?;
                // It is on screen too: it must not be thrown out from under it.
                entry.last_used = frame;
                Some(entry.cover())
            })
    }

    /// Asks the worker for a cover that is on screen and not loaded, unless it has
    /// been asked already or could not be loaded.
    fn ask(&mut self, key: &Key) {
        if let Some(asked) = self.pending.get_mut(key) {
            asked.frame = self.frame;
            return;
        }
        if self.failed.contains(key) {
            return;
        }
        let gave_way = {
            let mut requests = lock(&self.shared.requests);
            if requests.closed {
                return;
            }
            requests.push(self.frame, key.clone())
        };
        self.shared.wake.notify_one();
        if let Some(gave_way) = gave_way {
            // Not waiting any more: asked for again when its row is drawn again.
            self.pending.remove(&gave_way);
        }
        self.pending.insert(
            key.clone(),
            Asked {
                frame: self.frame,
                changes: self.changes,
            },
        );
    }
}

impl Drop for ArtCache {
    fn drop(&mut self) {
        // The worker ends: here if it waits for a request, and at its next answer
        // otherwise (nobody takes answers any more).
        lock(&self.shared.requests).closed = true;
        self.shared.wake.notify_all();
    }
}

/// Body of the worker thread: decodes what is asked for, one cover at a time, and
/// waits when [`RESULTS_HELD`] answers have not been taken.
fn run_worker(
    shared: &Shared,
    results: &SyncSender<(Key, Option<ArtImage>)>,
    load: impl Fn(&str, u32) -> Option<ArtImage>,
    ctx: &egui::Context,
) {
    loop {
        let key = {
            let mut requests = lock(&shared.requests);
            loop {
                if requests.closed {
                    return;
                }
                if let Some(key) = requests.take() {
                    break key;
                }
                requests = shared
                    .wake
                    .wait(requests)
                    .unwrap_or_else(|e| e.into_inner());
            }
        };
        let image = load(&key.id, key.size.pixels());
        if results.send((key, image)).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex};
    use std::time::{Duration, Instant};

    fn picture(width: u32, height: u32) -> ArtImage {
        ArtImage {
            width,
            height,
            rgba: vec![200; (width * height * 4) as usize],
        }
    }

    fn id(n: usize) -> String {
        format!("{n:016x}")
    }

    /// Waits until `done` says so; panics with `what` when it takes too long.
    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for: {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Waits until the worker has stopped decoding (nothing more is counted for a
    /// while), and returns how many it decoded.
    fn settled(count: &AtomicUsize) -> usize {
        let mut seen = count.load(Ordering::SeqCst);
        loop {
            std::thread::sleep(Duration::from_millis(150));
            let now = count.load(Ordering::SeqCst);
            if now == seen {
                return now;
            }
            seen = now;
        }
    }

    /// A door the stand-in decoder waits at, so that a test decides when it goes on.
    #[derive(Default)]
    struct Gate {
        open: Mutex<bool>,
        opened: Condvar,
    }

    impl Gate {
        fn wait(&self) {
            let mut open = self.open.lock().unwrap();
            while !*open {
                open = self.opened.wait(open).unwrap();
            }
        }

        fn open(&self) {
            *self.open.lock().unwrap() = true;
            self.opened.notify_all();
        }
    }

    /// A cache whose decoder writes down what it is asked for, in order, and waits at
    /// the gate before it answers with a small picture.
    fn recording_cache(ctx: &egui::Context) -> (ArtCache, Arc<Mutex<Vec<String>>>, Arc<Gate>) {
        let order = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(Gate::default());
        let cache = ArtCache::with_loader(
            {
                let (order, gate) = (Arc::clone(&order), Arc::clone(&gate));
                move |id, _| {
                    order.lock().unwrap().push(id.to_string());
                    gate.wait();
                    Some(picture(4, 4))
                }
            },
            ctx.clone(),
        );
        (cache, order, gate)
    }

    /// While no frame is drawn (the window is hidden; a phone's screen is off and the
    /// app plays on) nobody takes the decoded covers. The worker then waits with a
    /// few of them: it does not decode the whole backlog into memory.
    #[test]
    fn covers_do_not_pile_up_decoded_while_nothing_is_drawn() {
        let ctx = egui::Context::default();
        let decoded = Arc::new(AtomicUsize::new(0));
        let mut cache = ArtCache::with_loader(
            {
                let decoded = Arc::clone(&decoded);
                move |_, _| {
                    decoded.fetch_add(1, Ordering::SeqCst);
                    Some(picture(4, 4))
                }
            },
            ctx.clone(),
        );
        cache.begin_frame(&ctx);
        for n in 0..200 {
            assert!(cache.get(Some(&id(n)), false).is_none());
        }
        // (No frame from here on.)
        wait_for("the worker to begin", || decoded.load(Ordering::SeqCst) > 0);
        let waiting = settled(&decoded);
        assert!(
            waiting <= RESULTS_HELD + 1,
            "{waiting} covers were decoded for nobody"
        );
        // Frames are drawn again, with the same rows on screen: all of them come.
        wait_for("every cover", || {
            cache.begin_frame(&ctx);
            (0..200)
                .filter(|n| cache.get(Some(&id(*n)), false).is_some())
                .count()
                == 200
        });
        assert_eq!(decoded.load(Ordering::SeqCst), 200, "each was decoded once");
    }

    /// The requests that wait are served newest frame first, in the order of that
    /// frame; when too many wait, the oldest gives way.
    #[test]
    fn the_oldest_request_gives_way_when_too_many_wait() {
        let key = |n: usize| Key {
            id: id(n),
            size: ArtSize::Thumb,
        };
        let mut requests = Requests::default();
        assert_eq!(requests.take(), None);
        for n in 0..REQUESTS_KEPT {
            // (Three frames' worth.)
            let frame = (n * 3 / REQUESTS_KEPT) as u64;
            assert_eq!(requests.push(frame, key(n)), None);
        }
        assert_eq!(requests.push(3, key(1000)), Some(key(0)));
        assert_eq!(requests.push(3, key(1001)), Some(key(1)));
        assert_eq!(requests.waiting.len(), REQUESTS_KEPT);
        // The latest frame first, in its order; then the frame before it, in its.
        assert_eq!(requests.take(), Some(key(1000)));
        assert_eq!(requests.take(), Some(key(1001)));
        let first_of_frame_2 = (0..REQUESTS_KEPT)
            .find(|n| n * 3 / REQUESTS_KEPT == 2)
            .unwrap();
        assert_eq!(requests.take(), Some(key(first_of_frame_2)));
        assert_eq!(requests.take(), Some(key(first_of_frame_2 + 1)));
    }

    /// Until a cover is there in the size that is wanted, the same cover in another
    /// size is shown, with the shape it has.
    #[test]
    fn a_cover_in_another_size_stands_in_until_the_wanted_one_is_there() {
        let ctx = egui::Context::default();
        let gate = Arc::new(Gate::default());
        let mut cache = ArtCache::with_loader(
            {
                let gate = Arc::clone(&gate);
                move |_, pixels| {
                    if pixels == ArtSize::Large.pixels() {
                        gate.wait();
                    }
                    // (Three wide for two high, whatever the size.)
                    Some(picture(pixels / 2, pixels / 3))
                }
            },
            ctx.clone(),
        );
        let mut small = None;
        wait_for("the small cover", || {
            cache.begin_frame(&ctx);
            small = cache.get(Some("cover"), false);
            small.is_some()
        });
        let small = small.unwrap();
        assert_eq!(small.size, vec2(128.0, 85.0));
        // The large one is being decoded: the small one is given for it.
        cache.begin_frame(&ctx);
        assert_eq!(cache.get(Some("cover"), true), Some(small));
        gate.open();
        let mut large = None;
        wait_for("the large cover", || {
            cache.begin_frame(&ctx);
            large = cache
                .get(Some("cover"), true)
                .filter(|cover| *cover != small);
            large.is_some()
        });
        assert_eq!(large.unwrap().size, vec2(320.0, 213.0));
    }

    /// What has just come on screen is decoded before what waits from earlier frames;
    /// what is asked for in one frame, in the order it is drawn.
    #[test]
    fn the_covers_asked_for_last_are_decoded_first() {
        let ctx = egui::Context::default();
        let (mut cache, order, gate) = recording_cache(&ctx);
        cache.begin_frame(&ctx);
        cache.get(Some("first"), false);
        wait_for("the worker to take the first", || {
            order.lock().unwrap().len() == 1
        });
        // A screen of rows, while the worker is busy with the first …
        for n in 0..50 {
            cache.get(Some(&id(n)), false);
        }
        // … and in the next frame two more have scrolled in below them.
        cache.begin_frame(&ctx);
        for n in 0..52 {
            cache.get(Some(&id(n)), false);
        }
        gate.open();
        wait_for("the next covers", || order.lock().unwrap().len() >= 5);
        let order = order.lock().unwrap().clone();
        assert_eq!(
            order[..5],
            ["first".to_string(), id(50), id(51), id(0), id(1)]
        );
    }

    /// A row that has scrolled out of sight before its cover's turn came costs nothing
    /// more: the cover is not decoded, and one that was being decoded is not made a
    /// texture.
    #[test]
    fn a_cover_that_went_out_of_sight_before_its_turn_is_not_decoded() {
        let ctx = egui::Context::default();
        let (mut cache, order, gate) = recording_cache(&ctx);
        cache.begin_frame(&ctx);
        cache.get(Some("first"), false);
        wait_for("the worker to take the first", || {
            order.lock().unwrap().len() == 1
        });
        for n in 0..50 {
            cache.get(Some(&id(n)), false);
        }
        // Scrolled far on: other rows are on screen now, frame after frame.
        let mut shown = 0;
        let mut frames = 0;
        wait_for("the covers on screen", || {
            cache.begin_frame(&ctx);
            shown = (100..110)
                .filter(|n| cache.get(Some(&id(*n)), false).is_some())
                .count();
            frames += 1;
            if frames == 3 {
                gate.open();
            }
            shown == 10
        });
        // (Whatever the worker still had to do is done.)
        wait_for("the worker to finish", || {
            cache.begin_frame(&ctx);
            (100..110).for_each(|n| {
                cache.get(Some(&id(n)), false);
            });
            cache.counts().1 == 0
        });
        std::thread::sleep(Duration::from_millis(150));
        let mut expected: Vec<String> = (100..110).map(id).collect();
        expected.insert(0, "first".to_string());
        assert_eq!(*order.lock().unwrap(), expected);
        // The first was decoded for nothing, and is not held.
        let (textures, pending, uploads) = cache.counts();
        assert_eq!((textures, pending, uploads), (10, 0, 10));
    }

    /// A cover that is on screen arrives, however many are asked for at once: a
    /// request that had to give way to newer ones is made again while its row is seen.
    #[test]
    fn every_cover_on_screen_arrives_even_when_more_are_asked_for_than_wait() {
        let ctx = egui::Context::default();
        let mut cache = ArtCache::with_loader(|_, _| Some(picture(4, 4)), ctx.clone());
        const ON_SCREEN: usize = 700;
        wait_for("every cover", || {
            cache.begin_frame(&ctx);
            (0..ON_SCREEN)
                .filter(|n| cache.get(Some(&id(*n)), false).is_some())
                .count()
                == ON_SCREEN
        });
        assert_eq!(cache.counts().1, 0);
    }

    /// A cover that could not be loaded is asked for again when the library says that
    /// covers were made. That word can come before the answer to the first attempt is
    /// taken (the attempt itself started the making): the late "no picture" is then
    /// not what is known of the cover, and the cover is asked for again.
    #[test]
    fn a_late_no_picture_answer_does_not_undo_the_retry() {
        let ctx = egui::Context::default();
        let attempts = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Gate::default());
        let mut cache = ArtCache::with_loader(
            {
                let (attempts, gate) = (Arc::clone(&attempts), Arc::clone(&gate));
                move |_, _| {
                    // The first attempt finds no file; by the second it has been made.
                    if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        gate.wait();
                        return None;
                    }
                    Some(picture(4, 4))
                }
            },
            ctx.clone(),
        );
        cache.begin_frame(&ctx);
        assert!(cache.get(Some("cover"), false).is_none());
        wait_for("the first attempt", || attempts.load(Ordering::SeqCst) == 1);
        // The cover has been made again, and the library has said so.
        cache.library_changed();
        gate.open();
        wait_for("the cover", || {
            cache.begin_frame(&ctx);
            cache.get(Some("cover"), false).is_some()
        });
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    /// A cover that cannot be loaded is not asked for frame after frame: once, and
    /// once more each time the library says that covers may be there now.
    #[test]
    fn a_cover_that_cannot_be_loaded_is_asked_for_once_per_change_of_the_library() {
        let ctx = egui::Context::default();
        let attempts = Arc::new(AtomicUsize::new(0));
        let mut cache = ArtCache::with_loader(
            {
                let attempts = Arc::clone(&attempts);
                move |_, _| {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    None
                }
            },
            ctx.clone(),
        );
        let frames = |cache: &mut ArtCache, attempts_wanted: usize| {
            wait_for("the answer", || {
                cache.begin_frame(&ctx);
                assert!(cache.get(Some("cover"), false).is_none());
                attempts.load(Ordering::SeqCst) == attempts_wanted && cache.counts().1 == 0
            });
            for _ in 0..20 {
                cache.begin_frame(&ctx);
                assert!(cache.get(Some("cover"), false).is_none());
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(attempts.load(Ordering::SeqCst), attempts_wanted);
        };
        frames(&mut cache, 1);
        cache.library_changed();
        frames(&mut cache, 2);
    }

    /// A cover that is not square fills its square with its middle: it is cut to the
    /// square's shape, not pressed into it.
    #[test]
    fn a_cover_that_is_not_square_is_not_stretched_into_its_square() {
        let ctx = egui::Context::default();
        for (width, height) in [(300, 200), (200, 300), (256, 256)] {
            let mut cache =
                ArtCache::with_loader(move |_, _| Some(picture(width, height)), ctx.clone());
            let mut cover = None;
            wait_for("the cover", || {
                cache.begin_frame(&ctx);
                cover = cache.get(Some("cover"), false);
                cover.is_some()
            });
            let place = egui::Rect::from_min_size(egui::pos2(20.0, 30.0), egui::vec2(240.0, 240.0));
            let drawn = pictures_drawn(&ctx, |ui| {
                super::super::widgets::art(ui, place, cover, 6.0);
            });
            assert_eq!(drawn.len(), 1, "one picture is drawn");
            let (rect, uv) = drawn[0];
            assert_eq!(rect, place, "the square is filled");
            // The part of the picture that is shown has the shape of its place.
            let shown = egui::vec2(uv.width() * width as f32, uv.height() * height as f32);
            assert!(
                (shown.x / shown.y - 1.0).abs() < 0.01,
                "{width}x{height}: a part of {shown:?} pixels is shown in a square"
            );
            // It is the middle, and as much of it as fits.
            assert!((uv.center() - egui::pos2(0.5, 0.5)).length() < 0.001);
            assert!((uv.width().max(uv.height()) - 1.0).abs() < 0.001);

            // Where the cover itself is looked at, all of it is shown: as large as
            // fits into the square, in its middle, in its own shape.
            let drawn = pictures_drawn(&ctx, |ui| {
                super::super::widgets::art_whole(ui, place, cover, 6.0);
            });
            assert_eq!(drawn.len(), 1, "one picture is drawn");
            let (rect, uv) = drawn[0];
            assert_eq!(uv, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)));
            assert!(place.expand(0.001).contains_rect(rect));
            assert!((rect.center() - place.center()).length() < 0.001);
            assert!((rect.width().max(rect.height()) - 240.0).abs() < 0.001);
            let shape = width as f32 / height as f32;
            assert!((rect.width() / rect.height() - shape).abs() < 0.01);
        }
    }

    /// The rectangles that `draw` paints with a picture: where each is, and which part
    /// of its picture it shows.
    fn pictures_drawn(
        ctx: &egui::Context,
        mut draw: impl FnMut(&mut egui::Ui),
    ) -> Vec<(Rect, Rect)> {
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| draw(ui));
        // (The textures are not drawn anywhere here.)
        output.textures_delta.clear();
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Rect(rect) => rect.brush.as_ref().map(|brush| (rect.rect, brush.uv)),
                _ => None,
            })
            .collect()
    }

    /// Which part of a picture fills a place, and where a whole picture goes in one:
    /// for a wide and a tall picture, in a square and in a place that is not one.
    #[test]
    fn a_picture_is_cut_to_its_place_or_fitted_into_it() {
        let cover = |width: f32, height: f32| Cover {
            texture: egui::TextureId::default(),
            size: vec2(width, height),
        };
        let uv = |left: f32, top: f32, right: f32, bottom: f32| {
            Rect::from_min_max(pos2(left, top), pos2(right, bottom))
        };
        let close =
            |a: Rect, b: Rect| (a.min - b.min).length() < 0.001 && (a.max - b.max).length() < 0.001;
        let square = vec2(100.0, 100.0);
        // Three wide for two high: a sixth is cut off at the left and at the right.
        let cut = cover(600.0, 400.0).middle_for(square);
        assert!(close(cut, uv(1.0 / 6.0, 0.0, 5.0 / 6.0, 1.0)), "{cut:?}");
        // Two wide for three high: a sixth at the top and at the bottom.
        let cut = cover(400.0, 600.0).middle_for(square);
        assert!(close(cut, uv(0.0, 1.0 / 6.0, 1.0, 5.0 / 6.0)), "{cut:?}");
        // A square picture, and a picture of its place's shape: all of it.
        assert_eq!(
            cover(256.0, 256.0).middle_for(square),
            uv(0.0, 0.0, 1.0, 1.0)
        );
        let cut = cover(600.0, 400.0).middle_for(vec2(150.0, 100.0));
        assert!(close(cut, uv(0.0, 0.0, 1.0, 1.0)), "{cut:?}");
        // A square picture in a wide place: its middle band.
        let cut = cover(256.0, 256.0).middle_for(vec2(200.0, 100.0));
        assert!(close(cut, uv(0.0, 0.25, 1.0, 0.75)), "{cut:?}");

        let place = Rect::from_min_size(pos2(10.0, 20.0), square);
        let fitted = cover(600.0, 400.0).whole_in(place);
        let expected = Rect::from_center_size(place.center(), vec2(100.0, 200.0 / 3.0));
        assert!(close(fitted, expected), "{fitted:?}");
        let fitted = cover(400.0, 600.0).whole_in(place);
        let expected = Rect::from_center_size(place.center(), vec2(200.0 / 3.0, 100.0));
        assert!(close(fitted, expected), "{fitted:?}");
        assert!(close(cover(256.0, 256.0).whole_in(place), place));
        // (A small picture is made larger to fit, like every cover is.)
        assert!(close(cover(32.0, 32.0).whole_in(place), place));

        // No picture to speak of, or no place: nothing to divide by.
        assert_eq!(cover(0.0, 0.0).middle_for(square), uv(0.0, 0.0, 1.0, 1.0));
        assert_eq!(
            cover(300.0, 200.0).middle_for(Vec2::ZERO),
            uv(0.0, 0.0, 1.0, 1.0)
        );
        assert_eq!(cover(0.0, 0.0).whole_in(place), place);
    }

    #[test]
    fn nothing_goes_while_there_is_room() {
        let used = vec![(1, "a"), (2, "b"), (3, "c")];
        assert!(to_evict(used, 10, 3).is_empty());
    }

    #[test]
    fn the_ones_not_seen_for_longest_go_first_and_only_as_many_as_are_over() {
        let used = vec![(7, "c"), (2, "a"), (9, "e"), (5, "b"), (8, "d")];
        assert_eq!(to_evict(used, 20, 3), vec!["a", "b"]);
    }

    /// What made the album grid of a phone load its covers again in every frame: more
    /// covers on screen than are kept. They all stay.
    #[test]
    fn what_is_on_screen_stays_even_above_the_limit() {
        // Asked for in the frame before (9) and in this one (10).
        let used: Vec<(u64, u32)> = (0..12).map(|i| (9 + u64::from(i % 2), i)).collect();
        assert!(to_evict(used, 10, 4).is_empty());
    }

    #[test]
    fn above_the_limit_only_what_is_off_screen_goes() {
        // Six on screen, three scrolled away: the limit of four cannot be met, and the
        // three that are away are all that go.
        let mut used: Vec<(u64, &str)> = vec![(3, "old1"), (5, "old2"), (4, "old3")];
        used.extend([
            (9, "s1"),
            (10, "s2"),
            (10, "s3"),
            (9, "s4"),
            (10, "s5"),
            (10, "s6"),
        ]);
        assert_eq!(to_evict(used, 10, 4), vec!["old1", "old3", "old2"]);
    }
}
