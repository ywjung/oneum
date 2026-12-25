//! A feed: one PCM ring buffer and the decode thread that fills it.
//!
//! A new feed is created for every user-initiated start or seek. When a track ends
//! naturally the same feed continues with the next track, writing into the same ring,
//! which is what makes transitions gapless. Output of an abandoned feed lands in a ring
//! nobody reads, so stale audio can never leak into a newer feed.
use super::crossfeed::{Crossfeed, Crossfeeder};
use super::decoder::{SourceInfo, TrackDecoder, map_file_error, sanitize};
use super::dsp::{ReplayGainMode, ReplayGainSettings, replaygain_factor, to_stereo_laid_out};
use super::eq::{EqShared, Equalizer};
use super::limiter::PeakLimiter;
use super::pace::{self, Pacer};
use super::peq::{Corrector, PeqShared};
use super::render::FeedConsumer;
use super::resample::{Converter, StereoResampler};
use super::source::{Budget, FileInMemory, KeptFile, LoadCompletion};
use super::{PlaybackError, PlaybackErrorKind};
use crate::model::{ReplayGainTags, TrackId};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Ring capacity in seconds of audio. Large enough to ride out scheduling hiccups,
/// small enough that queue edits near a track boundary rarely need a re-feed.
const RING_SECONDS: f64 = 1.0;
/// How long the decode thread waits for the controller to announce the next track.
const NEXT_WAIT: Duration = Duration::from_millis(300);
const GAIN_RAMP_SECONDS: f32 = 0.05;
/// How long the decode thread sleeps when the ring has no room. The ring holds a second
/// of audio, so this is far from letting it run dry, and a paused feed costs almost nothing.
const RING_FULL_SLEEP: Duration = Duration::from_millis(10);
/// The decode thread waits for at least this much room (in seconds of audio) before
/// writing again, instead of trickling a few frames in after every sleep.
const RING_REFILL_SECONDS: f64 = 0.1;
/// How often the decode thread looks whether the next track can be opened or loaded
/// ahead.
const PRELOAD_CHECK: Duration = Duration::from_millis(250);
/// Crossfade: how much earlier than its end is needed the file of the track that is to
/// be mixed with it is opened. Time for a drive to spin up or a share to answer, and
/// not so long that a file is kept open all through a long track.
const OPEN_AHEAD_MS: u64 = 20_000;
/// Crossfade: a track that is not open yet when the end of the one before it is decoded
/// is waited for while the ring holds more than this (in seconds of audio)…
const RING_LOW_SECONDS: f64 = 0.3;
/// …and at least this long. (After a seek to the end of a song there may be next to
/// nothing in the ring, and a file that is there opens in a few milliseconds.)
const OPEN_WAIT: Duration = Duration::from_millis(500);
/// How often it is looked meanwhile whether the feed is still wanted.
const OPEN_LOOK: Duration = Duration::from_millis(5);

/// Unit tests only: a feed whose first request has this item id panics while decoding.
#[cfg(test)]
pub(crate) const TEST_PANIC_ITEM: u64 = 0x0DEC_0DE0_DEAD;

/// Unit tests only: a file whose name begins with this takes as many milliseconds to
/// be opened as the rest of its name says.
#[cfg(test)]
const TEST_OPENS_AFTER: &str = "opens_after_";

/// What to play: enough for the decode thread to work without touching the library.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackRequest {
    /// Queue item this playback belongs to.
    pub item_id: u64,
    pub track_id: TrackId,
    pub path: PathBuf,
    pub replaygain: ReplayGainTags,
    /// Crossfade: for how long the beginning of this track is mixed with the end of
    /// the one before it in the feed, in milliseconds. 0 (the first track of a feed,
    /// tracks of one album, crossfade switched off): the two are joined as they are.
    pub crossfade_ms: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum NextTrack {
    /// The controller has not decided yet.
    Pending,
    /// Nothing follows; the feed ends after the current track.
    End,
    Track(TrackRequest),
}

/// Slot through which the controller tells the decode thread what follows the current track.
pub struct NextSlot(Mutex<Announced>);

struct Announced {
    /// The item the decode thread is at (`None` until a feed has taken the slot).
    at: Option<u64>,
    next: NextTrack,
    /// What follows `next` in its turn, where the controller has said that too
    /// (`Pending`: it has not): what `next` is from the moment the decode thread
    /// takes the track that is `next` now.
    then: NextTrack,
    /// Whether `next` is what was said ahead (it was `then` until the decode thread
    /// took the track it is at) and the controller has not said yet what follows that
    /// track itself.
    ahead: bool,
    /// The longest a track can be asked to be mixed with the one before it as things
    /// stand (see [`NextSlot::set_longest_fade`]).
    longest_ms: u32,
}

impl NextSlot {
    pub fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(Announced {
            at: None,
            next: NextTrack::Pending,
            then: NextTrack::Pending,
            ahead: false,
            longest_ms: LONGEST_CROSSFADE_MS,
        })))
    }
    /// Says how long a crossfade can be asked for at most as things stand (the
    /// setting: none at all while crossfade is off). While it is not known what
    /// follows a track, no more than this is held back of it (see `hold_ms`): with
    /// crossfade off, a track of which nothing is known yet goes on as it is decoded.
    /// A controller that does not say holds the longest crossfade there is.
    pub fn set_longest_fade(&self, ms: u32) {
        if let Ok(mut slot) = self.0.lock() {
            slot.longest_ms = ms.min(LONGEST_CROSSFADE_MS);
        }
    }
    /// Says what follows the track the decode thread is at, whichever that is: for a
    /// controller that knows it (before the feed is started, or with nothing to follow
    /// whatever plays).
    pub fn set(&self, next: NextTrack) {
        if let Ok(mut slot) = self.0.lock() {
            slot.next = next;
            slot.then = NextTrack::Pending;
            slot.ahead = false;
        }
    }
    /// Says what follows the item `item_id`. Taken only while the decode thread is at
    /// that item (`false` when it is not): the controller hears of a track's start a
    /// moment after the fact, and by then the decode thread may have taken what follows
    /// and be at that. What follows the track before is then not what follows the one
    /// it is at (it would play that one twice); the controller says what does when it
    /// hears that it has started.
    pub fn set_after(&self, item_id: u64, next: NextTrack) -> bool {
        self.set_after_and_then(item_id, next, NextTrack::Pending)
    }
    /// Says what follows the item `item_id`, and what follows that track in its turn
    /// (`then`). The decode thread is at a track before the controller hears of it,
    /// and all of a short track is held back until it is known what follows it (see
    /// `hold_ms`): told only when the controller has heard of the start, the
    /// ring got nothing of such a track for as long as the controller took, and what
    /// it held before (which may be little: the track before it was short too, or its
    /// end is held to be mixed) was all there was to play. Told ahead, the track goes
    /// on as it is decoded. The controller still says what follows each track when it
    /// hears of its start, and that stands in place of this.
    ///
    /// Where the decode thread has gone on to the very track that is said to follow
    /// `item_id`, and what follows that one is still only what was said ahead, `then`
    /// stands in its place (and `false` is returned: of what follows `item_id`
    /// nothing was taken). That is how a controller that has not heard of the start
    /// yet takes back what it said ahead when the queue changes: said again for the
    /// track before, it is what follows the track the decode thread is at. Without
    /// it, an `End` said ahead stood until the controller heard of the start, and a
    /// short track's feed ended there although a song had been added behind it.
    pub fn set_after_and_then(&self, item_id: u64, next: NextTrack, then: NextTrack) -> bool {
        match self.0.lock() {
            Ok(mut slot) if slot.at.is_none_or(|at| at == item_id) => {
                slot.next = next;
                slot.then = then;
                slot.ahead = false;
                true
            }
            Ok(mut slot)
                if slot.ahead
                    && matches!(&next, NextTrack::Track(said) if Some(said.item_id) == slot.at) =>
            {
                slot.next = then;
                false
            }
            _ => false,
        }
    }
    /// The decode thread starts with the item `item_id`.
    fn begin(&self, item_id: u64) {
        if let Ok(mut slot) = self.0.lock() {
            slot.at = Some(item_id);
        }
    }
    /// The item the decode thread is at, once a feed has taken the slot.
    pub fn at(&self) -> Option<u64> {
        self.0.lock().ok()?.at
    }
    /// How much of the end of the current track is to be held back for the track that
    /// follows, in milliseconds: for as long as that one is mixed with it (0: not at
    /// all, or nothing follows). While the controller has not said what follows (it
    /// says so when it hears that a track has started, and the decode thread has gone
    /// on by then), as much as the longest crossfade that can be asked for takes
    /// ([`Self::set_longest_fade`]): whatever the answer is, the audio it is about has
    /// not gone by. (So with crossfade on, a track shorter than that, or of a
    /// length that is not known, gives the ring nothing until the answer comes, and
    /// the ring holds a second at most: the player says what follows a track together
    /// with the track where it can, [`Self::set_after_and_then`], and where it cannot
    /// it answers from its loop within milliseconds; nothing that may block belongs
    /// between its hearing that a track started and its answer,
    /// `Player::announce_next_after`.)
    fn hold_ms(&self) -> u32 {
        match self.0.lock().as_deref() {
            Ok(Announced {
                next: NextTrack::Track(next),
                ..
            }) => next.crossfade_ms,
            Ok(Announced {
                next: NextTrack::Pending,
                longest_ms,
                ..
            }) => *longest_ms,
            _ => 0,
        }
    }

    /// Unit tests only: the item the decode thread is at, what was said to follow it,
    /// and what was said to follow that.
    #[cfg(test)]
    pub(crate) fn told(&self) -> (Option<u64>, NextTrack, NextTrack) {
        let slot = self.0.lock().expect("lock");
        (slot.at, slot.next.clone(), slot.then.clone())
    }

    /// Unit tests only: the longest crossfade the controller said can be asked for.
    #[cfg(test)]
    pub(crate) fn longest_fade(&self) -> u32 {
        self.0.lock().expect("lock").longest_ms
    }

    /// What is announced right now, without taking it.
    fn peek(&self) -> NextTrack {
        match self.0.lock() {
            Ok(slot) => slot.next.clone(),
            Err(_) => NextTrack::End,
        }
    }
    /// Takes the announced track: the decode thread is at that track from here on,
    /// and what follows it is what was said to (`Pending` where nothing was). `End`
    /// stays in place.
    fn take(&self) -> NextTrack {
        match self.0.lock() {
            Ok(mut slot) => match &slot.next {
                NextTrack::Track(next) => {
                    slot.at = Some(next.item_id);
                    slot.ahead = true;
                    let then = std::mem::replace(&mut slot.then, NextTrack::Pending);
                    std::mem::replace(&mut slot.next, then)
                }
                other => other.clone(),
            },
            Err(_) => NextTrack::End,
        }
    }
}

/// ReplayGain settings readable from decode threads without locking.
pub struct RgShared {
    mode: AtomicU8,
    preamp_bits: AtomicU32,
    prevent_clipping: AtomicBool,
}

impl RgShared {
    pub fn new(settings: ReplayGainSettings) -> Arc<Self> {
        let s = Arc::new(Self {
            mode: AtomicU8::new(0),
            preamp_bits: AtomicU32::new(0),
            prevent_clipping: AtomicBool::new(true),
        });
        s.set(settings);
        s
    }
    pub fn set(&self, settings: ReplayGainSettings) {
        let mode = match settings.mode {
            ReplayGainMode::Off => 0,
            ReplayGainMode::Track => 1,
            ReplayGainMode::Album => 2,
        };
        self.mode.store(mode, Ordering::Relaxed);
        self.preamp_bits
            .store(settings.preamp_db.to_bits(), Ordering::Relaxed);
        self.prevent_clipping
            .store(settings.prevent_clipping, Ordering::Relaxed);
    }
    pub fn get(&self) -> ReplayGainSettings {
        ReplayGainSettings {
            mode: match self.mode.load(Ordering::Relaxed) {
                1 => ReplayGainMode::Track,
                2 => ReplayGainMode::Album,
                _ => ReplayGainMode::Off,
            },
            preamp_db: f32::from_bits(self.preamp_bits.load(Ordering::Relaxed)),
            prevent_clipping: self.prevent_clipping.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum FeedEvent {
    /// The decode thread started writing this track at output frame `at_frame` of the feed.
    TrackStarted {
        epoch: u16,
        item_id: u64,
        track_id: TrackId,
        at_frame: u64,
        /// Position inside the track (ms) that `at_frame` corresponds to.
        start_ms: u64,
        info: SourceInfo,
        /// What the peak limiter's counter (`FeedParams::limited`) stood at when the
        /// track began.
        limited_before: u64,
    },
    /// The track could not be opened or broke mid-way. The feed ends after what was written.
    TrackFailed {
        epoch: u16,
        item_id: u64,
        track_id: TrackId,
        error: PlaybackError,
    },
    /// The decode thread wrote its last frame; `total_frames` is the feed length.
    Finished { epoch: u16, total_frames: u64 },
}

pub struct FeedHandle {
    pub epoch: u16,
    cancel: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    written: Arc<AtomicU64>,
    consumer: Option<FeedConsumer>,
}

pub struct FeedParams {
    pub epoch: u16,
    pub out_rate: u32,
    pub first: TrackRequest,
    pub start_ms: u64,
    pub next: Arc<NextSlot>,
    pub rg: Arc<RgShared>,
    pub events: Sender<FeedEvent>,
    /// Memory playback: load each file into memory while it plays, and the next one
    /// ahead of time.
    pub memory: bool,
    /// The file of the track that plays, while it is in memory: shared by the feeds
    /// of one engine (see [`KeptFile`]). A feed changes it only while it is the feed
    /// the file was handed to ([`KeptFile::hand_to`], by its epoch).
    pub kept: Arc<KeptFile>,
    /// Counts the frames whose gain the peak limiter turned down (all feeds together).
    pub limited: Arc<AtomicU64>,
    /// The equalizer's settings; followed while the feed runs.
    pub eq: Arc<EqShared>,
    /// The headphone crossfeed setting (`Crossfeed::to_u8`); followed like the equalizer.
    pub crossfeed: Arc<AtomicU8>,
    /// The parametric correction profile; followed like the equalizer.
    pub peq: Arc<PeqShared>,
    /// How fast the songs of this feed go, as a multiple of their own speed (1.0: as
    /// they are). One for the whole feed: another speed is another feed.
    pub speed: f32,
    /// The filter a song's rate is raised with when the output runs at a whole
    /// multiple of it. One for the whole feed, like the speed.
    pub filter: super::upsample::Filter,
    /// Room correction: the impulse response everything is filtered with, last of
    /// all. One for the whole feed.
    pub room: Option<Arc<super::room::Impulse>>,
    /// Virtual speakers for headphones (`spatial`): every channel of a file through
    /// a speaker of its own, in place of the plain mix to two channels and of the
    /// crossfeed. One for the whole feed.
    pub spatial: bool,
}

impl FeedHandle {
    /// Starts decoding in a new thread. Returns `None` only if the thread cannot be spawned.
    pub fn spawn(params: FeedParams) -> Option<FeedHandle> {
        let capacity = ((f64::from(params.out_rate) * RING_SECONDS) as usize).max(4096) * 2;
        let (producer, consumer) = rtrb::RingBuffer::new(capacity);
        let cancel = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let written = Arc::new(AtomicU64::new(0));
        let epoch = params.epoch;
        let from_start = params.start_ms == 0;
        // (Here and not in the thread: what follows the first track may be said as
        // soon as this returns.)
        params.next.begin(params.first.item_id);
        let worker = Worker {
            current: (params.first.item_id, params.first.track_id),
            refill: ((f64::from(params.out_rate) * RING_REFILL_SECONDS) as usize * 2)
                .clamp(2, capacity / 2),
            params,
            producer,
            cancel: cancel.clone(),
            finished: finished.clone(),
            written: written.clone(),
            preload: None,
            current_load: None,
            current_file: None,
            next_in_memory: None,
            last_preload_check: Instant::now(),
        };
        std::thread::Builder::new()
            .name(format!("oneum-decode-{epoch}"))
            .spawn(move || worker.run())
            .ok()?;
        Some(FeedHandle {
            epoch,
            cancel,
            finished: finished.clone(),
            written,
            consumer: Some(FeedConsumer {
                epoch,
                consumer,
                finished,
                from_start,
            }),
        })
    }

    /// Unit tests only: a feed without a decode thread, which has written `written`
    /// frames so far and has finished or has not.
    #[cfg(test)]
    pub(crate) fn stand_in(epoch: u16, written: u64, finished: bool) -> FeedHandle {
        FeedHandle {
            epoch,
            cancel: Arc::new(AtomicBool::new(false)),
            finished: Arc::new(AtomicBool::new(finished)),
            written: Arc::new(AtomicU64::new(written)),
            consumer: None,
        }
    }

    /// Output frames written to the ring so far.
    pub fn written_frames(&self) -> u64 {
        self.written.load(Ordering::Relaxed)
    }
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }
    pub fn take_consumer(&mut self) -> Option<FeedConsumer> {
        self.consumer.take()
    }
    pub fn put_back_consumer(&mut self, consumer: FeedConsumer) {
        self.consumer = Some(consumer);
    }
}

impl Drop for FeedHandle {
    fn drop(&mut self) {
        // The thread notices within a few milliseconds; it is not joined so that a read
        // stuck on a dead drive can never block the controller.
        self.cancel.store(true, Ordering::Relaxed);
    }
}

struct Worker {
    /// `(item, track)` being decoded, for the failure report of a panic.
    current: (u64, TrackId),
    /// Samples of room to wait for when the ring is full.
    refill: usize,
    params: FeedParams,
    producer: rtrb::Producer<f32>,
    cancel: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    written: Arc<AtomicU64>,
    /// The track after the current one, being opened (and with memory playback loaded)
    /// ahead.
    preload: Option<Preload>,
    /// Memory playback: turns true when the current track is entirely in memory.
    current_load: Option<LoadCompletion>,
    /// Memory playback: the audio file the current track is read from, in memory. The
    /// next track of the same file (a CUE sheet's) reads it too instead of loading it
    /// again.
    current_file: Option<(PathBuf, FileInMemory)>,
    /// The announced next track, found to be read from `current_file`.
    next_in_memory: Option<PathBuf>,
    last_preload_check: Instant,
}

/// A file being opened ahead of its turn, on a thread of its own: opening can block for
/// seconds (a drive that has to spin up, a share that does not answer), and the decode
/// thread must go on feeding the track that is playing meanwhile.
struct Preload {
    path: PathBuf,
    opened: Receiver<OpenedAhead>,
    /// What came of it, once it has come.
    come: Option<OpenedAhead>,
}

/// What came of opening a file ahead.
enum OpenedAhead {
    /// The file, being read into memory.
    File(FileInMemory),
    /// Without memory playback: the file as it is decoded.
    Decoder(TrackDecoder),
    /// A track of a media server that did not fit into memory beside the one that
    /// plays: connected to. (In its turn it may fit.)
    Remote(super::remote::RemoteFile),
    /// It could not be opened, and why.
    Failed(PlaybackError),
    /// Nothing: the file opens and is not suited for memory playback (or not beside the
    /// one that plays), or the thread that opened it ended without a word.
    Nothing,
}

impl Preload {
    /// Begins to open `path`: for memory playback (`memory`; a track of a media server
    /// is read into memory in any case), or to be decoded as it is read.
    fn start(path: &std::path::Path, memory: bool) -> Option<Self> {
        let (tx, opened) = channel();
        let target = path.to_path_buf();
        std::thread::Builder::new()
            .name("oneum-preopen".into())
            .spawn(move || {
                #[cfg(test)]
                if let Some(ms) = target
                    .file_stem()
                    .and_then(|name| name.to_str()?.strip_prefix(TEST_OPENS_AFTER)?.parse().ok())
                {
                    std::thread::sleep(Duration::from_millis(ms));
                }
                // A failure is not reported from here: the track is opened again when
                // its turn comes, and fails then if it is still unreadable.
                let opened = match crate::model::http_address(&target) {
                    // A track of a media server: connected to, and loaded if it fits.
                    Some(url) => super::remote::RemoteFile::open(url).map(|file| {
                        file.into_memory(Budget::global())
                            .map_or_else(OpenedAhead::Remote, OpenedAhead::File)
                    }),
                    None if !memory => {
                        let opened = TrackDecoder::open(&target);
                        let _ = tx.send(match opened {
                            Ok(decoder) => OpenedAhead::Decoder(decoder),
                            Err(error) => OpenedAhead::Failed(error),
                        });
                        return;
                    }
                    // A track of a CUE sheet loads the sheet's audio file.
                    None => {
                        let file = crate::library::cue::real_file(&target);
                        FileInMemory::start(&file)
                            .map(|file| file.map_or(OpenedAhead::Nothing, OpenedAhead::File))
                    }
                };
                let _ = tx.send(opened.unwrap_or_else(|e| OpenedAhead::Failed(map_file_error(&e))));
            })
            .ok()?;
        Some(Self {
            path: path.to_path_buf(),
            opened,
            come: None,
        })
    }

    /// Whether it is known what came of it, now or within `up_to`.
    fn has_come(&mut self, up_to: Duration) -> bool {
        if self.come.is_none() {
            self.come = match self.opened.recv_timeout(up_to) {
                Ok(ahead) => Some(ahead),
                Err(RecvTimeoutError::Disconnected) => Some(OpenedAhead::Nothing),
                Err(RecvTimeoutError::Timeout) => None,
            };
        }
        self.come.is_some()
    }

    /// Whether it is known by now, and is not the file as it is going to be read: it
    /// did not open, or it opened and was not kept open. What was so a whole track ago
    /// says little of the time when it is needed.
    fn is_to_be_tried_again(&mut self) -> bool {
        self.has_come(Duration::ZERO)
            && !matches!(
                self.come,
                Some(OpenedAhead::File(_) | OpenedAhead::Decoder(_))
            )
    }

    /// What came of it, if that is known by now.
    fn by_now(mut self) -> Option<OpenedAhead> {
        self.has_come(Duration::ZERO);
        self.come
    }

    /// The decoder, or why there is none, as soon as that is known: a file that does
    /// not open here would not open anywhere else. Not waited for once the feed is
    /// given up (`cancel`). `None`: the thread has nothing to say of it.
    fn decoder(mut self, cancel: &AtomicBool) -> Option<Result<TrackDecoder, PlaybackError>> {
        while !self.has_come(RING_FULL_SLEEP) {
            if cancel.load(Ordering::Relaxed) {
                return Some(Err(PlaybackError {
                    kind: PlaybackErrorKind::FileUnreadable,
                    detail: "given up before it was open".into(),
                }));
            }
        }
        match self.come {
            Some(OpenedAhead::Decoder(decoder)) => Some(Ok(decoder)),
            Some(OpenedAhead::Failed(error)) => Some(Err(error)),
            _ => None,
        }
    }
}

impl Worker {
    /// Opens the decoder for `req`: from memory when memory playback is on (using the
    /// file loaded ahead, if it is this one), from the file otherwise.
    fn open_decoder(&mut self, req: &TrackRequest) -> Result<TrackDecoder, PlaybackError> {
        self.current_load = None;
        // A track of a media server on the network: read into memory while it plays
        // when it fits, whatever the memory playback setting says (see `remote.rs`).
        if let Some(url) = crate::model::http_address(&req.path) {
            self.next_in_memory = None;
            self.current_file = None;
            let ahead = self
                .preload
                .take()
                .filter(|p| p.path == req.path)
                .and_then(Preload::by_now);
            let (file, connected, failed) = match ahead {
                Some(OpenedAhead::File(file)) => (Some(file), None, None),
                Some(OpenedAhead::Remote(remote)) => (None, Some(remote), None),
                Some(OpenedAhead::Failed(error)) => (None, None, Some(error)),
                _ => (None, None, None),
            };
            // What a feed before this one took into memory of this very track (it
            // was fed anew: a seek, the next round of a section, another setting)
            // is read on, and not asked of the server from its first byte again.
            let kept = || self.params.kept.get(&req.path);
            return match file.or_else(kept) {
                Some(file) => {
                    self.current_load = Some(file.completion());
                    self.params.kept.set(self.params.epoch, &file);
                    TrackDecoder::open_in_memory(file)
                }
                None => {
                    // (Another track: the room of the one before counts for it.)
                    self.params.kept.clear(self.params.epoch);
                    // (It was asked for just now and the server did not answer: it is
                    // not asked again here, where the music would wait for that.)
                    if let Some(error) = failed {
                        return Err(error);
                    }
                    let file = match connected {
                        Some(file) => file,
                        None => {
                            super::remote::RemoteFile::open(url).map_err(|e| map_file_error(&e))?
                        }
                    };
                    let (decoder, kept) =
                        TrackDecoder::open_remote_keeping(file, Budget::global())?;
                    self.current_load = kept.as_ref().map(FileInMemory::completion);
                    if let Some(kept) = &kept {
                        self.params.kept.set(self.params.epoch, kept);
                    }
                    Ok(decoder)
                }
            };
        }
        if !self.params.memory {
            // (What was opened ahead may be a track that did not get its turn.)
            let ahead = self.preload.take().filter(|p| p.path == req.path);
            self.params.kept.clear(self.params.epoch);
            return ahead
                .and_then(|p| p.decoder(&self.cancel))
                .unwrap_or_else(|| TrackDecoder::open(&req.path));
        }
        // What is decided about the track after the one opened now is decided again.
        self.next_in_memory = None;
        // A track of a CUE sheet is read from the sheet's audio file (the sheet is read
        // once, for the file and the stretch).
        let segment = crate::library::cue::resolve(&req.path);
        let real = segment
            .as_ref()
            .map_or_else(|| req.path.clone(), |s| s.audio.clone());
        let ahead = self
            .preload
            .take()
            .filter(|p| p.path == req.path)
            .and_then(Preload::by_now);
        let (ahead, failed) = match ahead {
            Some(OpenedAhead::File(file)) => (Some(file), None),
            Some(OpenedAhead::Failed(error)) => (None, Some(error)),
            _ => (None, None),
        };
        // The same file as the track before (a CUE sheet's), or the one a feed
        // before this one has in memory of this very track (see above).
        let same_file = self
            .current_file
            .as_ref()
            .filter(|(path, _)| *path == real)
            .map(|(_, file)| file.share())
            .or_else(|| self.params.kept.get(&real));
        let file = match ahead.or(same_file) {
            Some(file) => Some(file),
            None => {
                // Another file: what is held of the one before is let go of first,
                // so that its room counts for this one.
                self.current_file = None;
                self.params.kept.clear(self.params.epoch);
                if let Some(error) = failed {
                    return Err(error);
                }
                FileInMemory::start(&real).map_err(|e| map_file_error(&e))?
            }
        };
        match file {
            Some(file) => {
                self.current_load = Some(file.completion());
                self.params.kept.set(self.params.epoch, &file);
                self.current_file = Some((real, file.share()));
                TrackDecoder::open_in_memory(file)?.within(segment.as_ref())
            }
            // Too large for memory: streamed like without memory playback.
            None => {
                self.current_file = None;
                TrackDecoder::open_located(&req.path, segment.as_ref())
            }
        }
    }

    /// Opens the track the controller has announced to follow ahead of its turn, on a
    /// thread of its own (see [`Preload`]). `left_ms`: how much of the current track is
    /// still to be decoded, where that is known.
    ///
    /// Memory playback: once the current track is in memory. One file is read at a time,
    /// and the disk is used long before the track boundary: a drive that went to sleep
    /// during a long track has the whole track to wake up.
    ///
    /// A track that is to be mixed with the end of this one: shortly before that end is
    /// needed. (One that follows without a fade is opened in its turn: what is decoded
    /// of this one is in the ring by then, and plays meanwhile.)
    fn preload_next(&mut self, left_ms: Option<u64>) {
        if self.last_preload_check.elapsed() < PRELOAD_CHECK {
            return;
        }
        // (Looked at this often, whatever is found: what follows is asked for under a
        // lock, and this runs for every block that is decoded.)
        self.last_preload_check = Instant::now();
        match self.params.next.peek() {
            NextTrack::Track(next) => {
                // Memory playback, or the next track is one of a media server: that one
                // is connected to (and loaded) before its turn whatever the setting
                // says, so that the music does not wait for the network at the end of
                // this track.
                let loads = self.params.memory || crate::model::http_address(&next.path).is_some();
                let due = if loads {
                    self.current_load.as_ref().is_none_or(|c| c.is_complete())
                } else {
                    let ahead = u64::from(next.crossfade_ms) + HOLD_AHEAD_MS + OPEN_AHEAD_MS;
                    next.crossfade_ms > 0 && left_ms.is_none_or(|left| left <= ahead)
                };
                if due {
                    self.open_ahead(&next);
                }
            }
            NextTrack::End => self.preload = None,
            // Not decided yet (or already taken): keep what is there.
            NextTrack::Pending => {}
        }
    }

    /// Begins to open `next` ahead of its turn, unless that was begun already.
    fn open_ahead(&mut self, next: &TrackRequest) {
        // Once per track that is announced: a file that cannot be loaded ahead (too
        // large, unreadable) is not tried again and again.
        let decided = self.preload.as_ref().is_some_and(|p| p.path == next.path)
            || self.next_in_memory.as_ref() == Some(&next.path);
        if decided {
            return;
        }
        // The next track of the same CUE sheet's file: it is in memory already.
        let in_memory = crate::library::cue::sheet_of(&next.path).is_some()
            && self.current_file.as_ref().is_some_and(|(path, _)| {
                *path == crate::library::cue::real_file(&next.path).as_ref()
            });
        if in_memory {
            self.preload = None;
            self.next_in_memory = Some(next.path.clone());
        } else {
            self.preload = Preload::start(&next.path, self.params.memory);
        }
    }

    /// Whether `next`, which is to be mixed with the end of the track that was just
    /// decoded, is open, or is so before the ring runs low. That end is held back for
    /// it, seconds of music that nobody hears while the file is waited for: it is
    /// waited for only as long as there is something else to play.
    fn opens_in_time(&mut self, next: &TrackRequest) -> bool {
        // (A track so short that it was not looked at while it was decoded.)
        self.open_ahead(next);
        let low = (f64::from(self.params.out_rate) * RING_LOW_SECONDS) as usize * 2;
        let since = Instant::now();
        // (Without a file being opened: it is in memory, or no thread can be had.)
        while let Some(ahead) = self.preload.as_mut() {
            if ahead.has_come(OPEN_LOOK) {
                break;
            }
            let in_ring = self.producer.buffer().capacity() - self.producer.slots();
            if self.cancelled() || (in_ring < low && since.elapsed() >= OPEN_WAIT) {
                return false;
            }
        }
        true
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Blocks until all samples are in the ring. Returns false when cancelled.
    fn push_all(&mut self, samples: &[f32]) -> bool {
        let mut offset = 0;
        while offset < samples.len() {
            if self.cancelled() {
                return false;
            }
            // Keep whole frames together so the reader always sees an even sample count.
            let free = self.producer.slots() & !1;
            let rest = samples.len() - offset;
            if free < rest.min(self.refill) {
                std::thread::sleep(RING_FULL_SLEEP);
                continue;
            }
            let n = free.min(rest);
            let Ok(mut chunk) = self.producer.write_chunk(n) else {
                continue;
            };
            let (a, b) = chunk.as_mut_slices();
            a.copy_from_slice(&samples[offset..offset + a.len()]);
            b.copy_from_slice(&samples[offset + a.len()..offset + n]);
            chunk.commit_all();
            offset += n;
        }
        true
    }

    /// Sends `samples` through the peak limiter and on into the ring. Returns the
    /// frames written (the limiter keeps its look-ahead back), `None` when cancelled.
    fn push_limited(
        &mut self,
        limiter: &mut PeakLimiter,
        samples: &[f32],
        scratch: &mut Vec<f32>,
    ) -> Option<u64> {
        scratch.clear();
        let before = limiter.limited_frames();
        limiter.process(samples, scratch);
        self.finish_push(limiter, before, scratch)
    }

    /// Writes what the limiter still holds: the end of the feed.
    fn push_limiter_tail(
        &mut self,
        limiter: &mut PeakLimiter,
        scratch: &mut Vec<f32>,
    ) -> Option<u64> {
        scratch.clear();
        let before = limiter.limited_frames();
        limiter.flush(scratch);
        self.finish_push(limiter, before, scratch)
    }

    fn finish_push(&mut self, limiter: &PeakLimiter, before: u64, ready: &[f32]) -> Option<u64> {
        let newly = limiter.limited_frames() - before;
        if newly > 0 {
            self.params.limited.fetch_add(newly, Ordering::Relaxed);
        }
        self.push_all(ready).then_some((ready.len() / 2) as u64)
    }

    fn wait_next(&mut self) -> Option<TrackRequest> {
        let deadline = Instant::now() + NEXT_WAIT;
        loop {
            match self.params.next.take() {
                NextTrack::Track(req) => {
                    // What did not open ahead is tried once more now that its turn has
                    // come: a share may have come back since. And a server that was
                    // only connected to then may be gone now.
                    if (self.preload.as_mut()).is_some_and(Preload::is_to_be_tried_again) {
                        self.preload = None;
                    }
                    return Some(req);
                }
                NextTrack::End => return None,
                NextTrack::Pending => {
                    if self.cancelled() || Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    fn send(&self, event: FeedEvent) {
        let _ = self.params.events.send(event);
    }

    /// Thread body. Whatever happens inside the decoder, the feed always ends with
    /// `finished` set and a `Finished` event (unless it was cancelled), so the player can
    /// never be left waiting for audio that will not come.
    fn run(mut self) {
        let epoch = self.params.epoch;
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.decode_tracks()));
        match outcome {
            Ok(true) => {}
            // Cancelled: nobody listens to this feed any more.
            Ok(false) => return,
            Err(_) => {
                tracing::error!("decode thread panicked; skipping the track");
                let (item_id, track_id) = self.current;
                self.send(FeedEvent::TrackFailed {
                    epoch,
                    item_id,
                    track_id,
                    error: PlaybackError {
                        kind: PlaybackErrorKind::Corrupt,
                        detail: "decoder panicked".into(),
                    },
                });
            }
        }
        let written = self.written.load(Ordering::Relaxed);
        self.finished.store(true, Ordering::Release);
        self.send(FeedEvent::Finished {
            epoch,
            total_frames: written,
        });
    }

    /// Decodes track after track into the ring. Returns false when cancelled.
    fn decode_tracks(&mut self) -> bool {
        let epoch = self.params.epoch;
        let out_rate = self.params.out_rate;
        let mut req = self.params.first.clone();
        let mut start_ms = self.params.start_ms;
        let mut written: u64 = 0;
        let mut resampler: Option<Converter> = None;
        // Output frames written before the current resampler instance was created.
        let mut chain_base: u64 = 0;
        let mut decoded: Vec<f32> = Vec::new();
        let mut stereo: Vec<f32> = Vec::new();
        let mut resampled: Vec<f32> = Vec::new();
        // Another speed than the songs' own: each song then goes through a pacer, at
        // a rate the pacer keeps up with (`mid_rate`: the output's, or below it), and
        // from there to the output's rate. Nothing is carried from song to song.
        let speed = self.params.speed;
        let pacing = Pacer::new(out_rate.max(1), speed).is_some();
        let mid_rate = if pacing {
            pace::working_rate(out_rate)
        } else {
            out_rate
        };
        // The pacer goes on from one song into the next where they follow each other
        // without a gap: drained and made anew at each, it gave every song a fade in
        // and out (its first and last pieces are half a window) and lost what it
        // still held of the end. It is finished where a crossfade begins (the end
        // that is mixed has to be whole) and at the end of the feed.
        let mut pacer: Option<Pacer> = None;
        let mut raiser: Option<StereoResampler> = None;
        let mut paced: Vec<f32> = Vec::new();
        let mut raised: Vec<f32> = Vec::new();
        // Where the pacer's sound begins in what is written (in output frames), and
        // how many frames (at `mid_rate`) it has been given since: where a song begins
        // in what it gives is that many frames at the speed.
        let mut pace_base: u64 = 0;
        let mut pace_fed: u64 = 0;
        // What the pacer had been given when the converter before it was made.
        let mut converter_fed: u64 = 0;
        // The last stage before the ring, one for the whole feed: it runs across track
        // boundaries like the audio does. `written` counts what has left it.
        let mut limiter = PeakLimiter::new(out_rate);
        let mut limited: Vec<f32> = Vec::new();
        // The equalizer, in front of the limiter and like it one for the whole feed.
        let mut eq_version = self.params.eq.version();
        let mut eq = Equalizer::new(out_rate, self.params.eq.get());
        // (Virtual speakers give each ear its part of the other channel themselves:
        // with them there is no crossfeed.)
        let crossfeed_now = |params: &FeedParams| match params.spatial {
            true => Crossfeed::Off,
            false => Crossfeed::from_u8(params.crossfeed.load(Ordering::Relaxed)),
        };
        let mut crossfeed = Crossfeeder::new(out_rate, crossfeed_now(&self.params));
        // The parametric correction, between the equalizer and the crossfeed.
        let mut peq_version = self.params.peq.version();
        let mut corrector = Corrector::new(out_rate, self.params.peq.get().as_deref());
        let mut room = self
            .params
            .room
            .as_deref()
            .map(|impulse| super::room::Convolver::new(impulse, out_rate));
        // How late the room's correction lets the music out (see `Convolver::delay_frames`).
        let room_delay = room.as_ref().map_or(0, |room| room.delay_frames() as u64);
        let mut gain_now = 1.0f32;
        // The next track's decoder when it was opened early: a DSD track's last frames
        // are computed with the beginning of the one after it.
        let mut opened: Option<Result<TrackDecoder, PlaybackError>> = None;
        // Crossfade. While the track that follows is to be mixed with the end of the
        // current one, that end is not known until the track is over: the last so many
        // milliseconds of what the current track gives (after its gain and the rate
        // conversion, before the stages that run over the joined stream) are held back
        // here, and go on as later audio pushes them out. So they are while it is not
        // known yet what follows (see `NextSlot::hold_ms`): the controller's answer
        // must not come too late for a track that is decoded faster than it is told.
        let mut held: VecDeque<f32> = VecDeque::new();
        // The held end of the track before, while it is mixed into the beginning of
        // the current one: its samples, and how many of its frames are mixed already.
        let mut mixing: Option<(Vec<f32>, usize)> = None;
        let mut released: Vec<f32> = Vec::new();
        // The virtual speakers, while a file is played through them. They go on from
        // one song into the next of the same kind as the audio does (what they still
        // give of the end of a song is under the beginning of the next), and are made
        // anew for a song of another kind.
        let mut speakers: Option<super::spatial::Renderer> = None;
        // What speakers that were let go for a song of another kind still gave of the
        // end of the song before (see `Renderer::finish`), where the two songs have
        // one sample rate: it lies under the beginning of the song that follows, frame
        // for frame, as it would have with speakers that went on. (The sound of a
        // speaker arrives a couple of milliseconds after it was played: dropped with
        // the speakers, the end of the song was missing and the next one began from
        // silence.)
        let mut carry: Vec<f32> = Vec::new();
        // The stages that run over the joined stream, and into the ring: the settings
        // may change while playing (the equalizer glides, the others fade over).
        macro_rules! stages {
            ($block:expr) => {{
                let block: &mut Vec<f32> = $block;
                // In pieces the ring has room for at once: what was held back of a
                // track is seconds of audio when it is let go, and the count of what
                // is written (which the engine waits for before it plays a feed, and
                // by which a reader may take no more than was written) moves on only
                // when a piece is in the ring.
                for piece in block.chunks_mut(self.refill) {
                    // (The last use of the stages reads the versions no more.)
                    let version = self.params.eq.version();
                    if version != eq_version {
                        #[allow(unused_assignments)]
                        {
                            eq_version = version;
                        }
                        eq.set(self.params.eq.get());
                    }
                    // A sample that the gain or the rate conversion pushed out of the
                    // number range must not get into the filters (it would stay in
                    // them), and what leaves them must be numbers.
                    sanitize(piece);
                    eq.process(piece);
                    let version = self.params.peq.version();
                    if version != peq_version {
                        #[allow(unused_assignments)]
                        {
                            peq_version = version;
                        }
                        corrector.set(self.params.peq.get().as_deref());
                    }
                    corrector.process(piece);
                    crossfeed.set(crossfeed_now(&self.params));
                    crossfeed.process(piece);
                    // The room's correction is for what comes out of the speakers: the
                    // last thing done to the sound.
                    if let Some(room) = room.as_mut() {
                        room.process(piece);
                    }
                    sanitize(piece);
                    match self.push_limited(&mut limiter, piece, &mut limited) {
                        Some(frames) => written += frames,
                        None => return false,
                    }
                    self.written.store(written, Ordering::Relaxed);
                }
            }};
        }

        // What was held back of a track (see `deliver!`) goes on to the stages as it is.
        macro_rules! release_held {
            () => {{
                if !held.is_empty() {
                    released.clear();
                    released.extend(held.drain(..));
                    stages!(&mut released);
                }
            }};
        }

        // What a track gives at the output's rate, on its way to the stages above: the
        // end of the track before fades out under its beginning, and its own end is
        // held back while the next one is to be mixed with it: for `$hold` milliseconds,
        // which is what the slot says while the track is being decoded, and the fade
        // of the track that was taken once the slot has been asked for it (from then
        // on the slot speaks of what follows that one).
        macro_rules! deliver {
            ($ready:expr, $left_ms:expr, $hold:expr) => {{
                let ready: &mut Vec<f32> = $ready;
                // What is still to come of the track, where that is known.
                let left_ms: Option<u64> = $left_ms;
                // The end of the track before fades out under this beginning.
                if let Some((tail, done)) = mixing.as_mut() {
                    mix_in(tail, done, ready);
                    if *done * 2 >= tail.len() {
                        mixing = None;
                    }
                }
                // The end of this track is held back while the next one is to be
                // mixed with it (not that of a DSD track, whose last frames are
                // made with the next track's first ones: see `held_of`).
                let hold_ms: u32 = $hold;
                // Only the end is held. Far from it (where the track's length is
                // known) everything goes on at once: held from its first frame, a
                // track would be heard only when as much of it as the fade is long
                // had been decoded, after every start and every seek.
                let far = held.is_empty()
                    && left_ms.is_some_and(|left| left > u64::from(hold_ms) + HOLD_AHEAD_MS);
                let hold_ms = if far { 0 } else { hold_ms };
                if hold_ms > 0 {
                    held.extend(ready.iter());
                    ready.clear();
                    let keep = frames_of(hold_ms, out_rate) * 2;
                    if held.len() > keep {
                        ready.extend(held.drain(..held.len() - keep));
                    }
                } else if !held.is_empty() {
                    // Not to be mixed after all (or what follows is known now, and is
                    // not to be mixed in): what was held goes on, in its place.
                    held.extend(ready.iter());
                    ready.clear();
                    ready.extend(held.drain(..));
                }
                if !ready.is_empty() {
                    stages!(ready);
                }
            }};
        }

        // What the virtual speakers still give of a song when its last frame has gone
        // in (see `Renderer::finish`; at the song's gain already), on the way the song
        // went: through its rate conversion and the pacer, and on behind what was held
        // back of it. For where nothing of another song comes over it: the end of the
        // feed, and a song at another sample rate. (A conversion that fails here costs
        // these milliseconds and no more.)
        macro_rules! tail_out {
            ($tail:expr) => {{
                let tail: &mut Vec<f32> = $tail;
                let converted = match resampler.as_mut() {
                    Some(rs) => {
                        resampled.clear();
                        if rs.process(tail, &mut resampled).is_err() {
                            resampled.clear();
                        }
                        &mut resampled
                    }
                    None => tail,
                };
                let ready = match pacer.as_mut() {
                    Some(pacer) => {
                        // (At the end of the feed nothing reads the count any more.)
                        #[allow(unused_assignments)]
                        {
                            pace_fed += (converted.len() / 2) as u64;
                        }
                        paced.clear();
                        pacer.process(converted, &mut paced);
                        match raiser.as_mut() {
                            Some(raiser) => {
                                raised.clear();
                                if raiser.process(&paced, &mut raised).is_err() {
                                    raised.clear();
                                }
                                &mut raised
                            }
                            None => &mut paced,
                        }
                    }
                    None => converted,
                };
                deliver!(ready, Some(0), 0);
            }};
        }

        'tracks: loop {
            self.current = (req.item_id, req.track_id);
            let fail = |error: PlaybackError| FeedEvent::TrackFailed {
                epoch,
                item_id: req.item_id,
                track_id: req.track_id,
                error,
            };
            let opening = match opened.take() {
                Some(early) => early,
                None => self.open_decoder(&req),
            };
            let mut dec = match opening {
                Ok(d) => d,
                Err(e) => {
                    self.send(fail(e));
                    break 'tracks;
                }
            };
            dec.defer_tail();
            let info = dec.info().clone();
            let same_kind = speakers
                .as_ref()
                .is_some_and(|s| s.is_for(info.sample_rate, info.channels, info.layout));
            if self.params.spatial && !same_kind {
                // The speakers of the song before are let go, and what they still give
                // of its end is not: under the beginning of this song where the two
                // have one sample rate (as with speakers that go on), and behind the
                // song before, on its own way, where they have not.
                if let Some(mut before) = speakers.take() {
                    let mut tail = Vec::new();
                    before.finish(&mut tail);
                    for sample in &mut tail {
                        *sample *= gain_now;
                    }
                    if before.rate() == info.sample_rate {
                        carry = tail;
                    } else {
                        tail_out!(&mut tail);
                    }
                }
                // (`None` for channels no arrangement of speakers is known for: the
                // plain mix below.)
                speakers =
                    super::spatial::Renderer::new(info.sample_rate, info.channels, info.layout);
            }
            if start_ms > 0 {
                let frame = start_ms.saturating_mul(u64::from(info.sample_rate)) / 1000;
                if let Err(e) = dec.seek(frame) {
                    self.send(fail(e));
                    break 'tracks;
                }
            }
            // Keep the resampler across tracks of the same rate so the signal stays continuous.
            let needs_resampling = info.sample_rate != mid_rate;
            let reusable = resampler
                .as_ref()
                .is_some_and(|r| needs_resampling && r.in_rate() == info.sample_rate);
            if !reusable && let Some(mut old) = resampler.take() {
                resampled.clear();
                if old.flush(&mut resampled).is_ok() {
                    // (Before a pacer that goes on, what the converter held is the
                    // end of the song before, at the pacer's rate.)
                    match pacer.as_mut() {
                        Some(pacer) => {
                            pace_fed += (resampled.len() / 2) as u64;
                            paced.clear();
                            pacer.process(&resampled, &mut paced);
                            let ready = match raiser.as_mut() {
                                Some(raiser) => {
                                    raised.clear();
                                    if raiser.process(&paced, &mut raised).is_err() {
                                        raised.clear();
                                    }
                                    &mut raised
                                }
                                None => &mut paced,
                            };
                            stages!(ready);
                        }
                        None => stages!(&mut resampled),
                    }
                }
            }
            if pacing && pacer.is_none() {
                pacer = Pacer::new(mid_rate, speed);
                pace_base = written + limiter.held_frames();
                pace_fed = 0;
                raiser = match (mid_rate != out_rate)
                    .then(|| StereoResampler::new(mid_rate, out_rate))
                {
                    None => None,
                    Some(Ok(raiser)) => Some(raiser),
                    Some(Err(detail)) => {
                        self.send(fail(PlaybackError {
                            kind: PlaybackErrorKind::Unsupported,
                            detail,
                        }));
                        break 'tracks;
                    }
                };
            }
            if !reusable && needs_resampling {
                match Converter::new(info.sample_rate, mid_rate, self.params.filter) {
                    Ok(r) => {
                        resampler = Some(r);
                        chain_base = written + limiter.held_frames();
                        converter_fed = pace_fed;
                    }
                    Err(detail) => {
                        self.send(fail(PlaybackError {
                            kind: PlaybackErrorKind::Unsupported,
                            detail,
                        }));
                        break 'tracks;
                    }
                }
            }
            // At another speed: where the song begins in what the pacer gives, from
            // what it has been given before it (within the pacer's own delay, some
            // tens of milliseconds).
            let at_frame = match &resampler {
                _ if pacing => {
                    let before = match &resampler {
                        Some(r) => converter_fed + r.expected_out_frames(),
                        None => pace_fed,
                    };
                    let out_per_fed =
                        f64::from(out_rate) / (f64::from(mid_rate) * f64::from(speed));
                    pace_base + (before as f64 * out_per_fed).round() as u64
                }
                Some(r) => chain_base + r.expected_out_frames(),
                None => written + limiter.held_frames(),
            };
            self.send(FeedEvent::TrackStarted {
                epoch,
                item_id: req.item_id,
                track_id: req.track_id,
                // (Heard as late as the room's correction lets it out.)
                at_frame: at_frame + room_delay,
                start_ms,
                info: info.clone(),
                limited_before: self.params.limited.load(Ordering::Relaxed),
            });
            // A different track is a different signal: its gain applies from its first sample.
            gain_now = replaygain_factor(&req.replaygain, &self.params.rg.get());
            let ramp_step = 1.0 / (GAIN_RAMP_SECONDS * info.sample_rate as f32);
            // What follows, when it had to be known before this track's end (see above).
            let mut followed: Option<Option<TrackRequest>> = None;
            // Where in the track the decoding began, and how many frames it has given
            // since: how far the end is (see `deliver!`).
            let begun_at = start_ms.saturating_mul(u64::from(info.sample_rate)) / 1000;
            let mut taken = 0u64;

            loop {
                if self.cancelled() {
                    return false;
                }
                #[cfg(test)]
                assert!(
                    self.params.first.item_id != TEST_PANIC_ITEM,
                    "test: decoder panic"
                );
                self.preload_next(left_ms(&info, begun_at, taken, speed));
                let mut last = false;
                match dec.next(&mut decoded) {
                    Ok(true) => {}
                    Ok(false) if dec.holds_tail() => {
                        // DSD: the last frames depend on what follows. When that is
                        // DSD of the same kind, the two convert as one stream.
                        // (Not when that is mixed with the end of this one: nothing
                        // follows these frames then, and the file is waited for only
                        // as `opens_in_time` says.)
                        let next = self.wait_next();
                        let mut early = (next.as_ref())
                            .filter(|next| next.crossfade_ms == 0)
                            .map(|next| self.open_decoder(next));
                        let following = match early.as_mut() {
                            Some(Ok(d)) => Some(d),
                            _ => None,
                        };
                        if let Err(e) = dec.finish(following, &mut decoded) {
                            self.send(fail(e));
                            break 'tracks;
                        }
                        followed = Some(next);
                        opened = early;
                        last = true;
                    }
                    Ok(false) => break,
                    Err(e) => {
                        self.send(fail(e));
                        break 'tracks;
                    }
                }
                if !decoded.is_empty() {
                    taken += (decoded.len() / info.channels.max(1)) as u64;
                    stereo.clear();
                    match speakers.as_mut() {
                        Some(speakers) => speakers.process(&decoded, &mut stereo),
                        None => {
                            to_stereo_laid_out(&decoded, info.channels, info.layout, &mut stereo)
                        }
                    }
                    // Settings may change while playing: ramp towards the new gain.
                    let target = replaygain_factor(&req.replaygain, &self.params.rg.get());
                    if (gain_now - target).abs() > f32::EPSILON {
                        for frame in stereo.as_chunks_mut::<2>().0 {
                            if gain_now < target {
                                gain_now = (gain_now + ramp_step).min(target);
                            } else if gain_now > target {
                                gain_now = (gain_now - ramp_step).max(target);
                            }
                            frame[0] *= gain_now;
                            frame[1] *= gain_now;
                        }
                    } else if gain_now != 1.0 {
                        for s in &mut stereo {
                            *s *= gain_now;
                        }
                    }
                    // The end of the song before, as its speakers still gave it.
                    if !carry.is_empty() {
                        let under = carry.len().min(stereo.len());
                        for (sample, before) in stereo.iter_mut().zip(carry.drain(..under)) {
                            *sample += before;
                        }
                    }
                    let converted = match resampler.as_mut() {
                        Some(rs) => {
                            resampled.clear();
                            if let Err(detail) = rs.process(&stereo, &mut resampled) {
                                self.send(fail(PlaybackError {
                                    kind: PlaybackErrorKind::Corrupt,
                                    detail,
                                }));
                                break 'tracks;
                            }
                            &mut resampled
                        }
                        None => &mut stereo,
                    };
                    // At another speed: through the pacer, and up to the output's
                    // rate where the pacer works below it.
                    let ready = match pacer.as_mut() {
                        Some(pacer) => {
                            pace_fed += (converted.len() / 2) as u64;
                            paced.clear();
                            pacer.process(converted, &mut paced);
                            match raiser.as_mut() {
                                Some(raiser) => {
                                    raised.clear();
                                    if let Err(detail) = raiser.process(&paced, &mut raised) {
                                        self.send(fail(PlaybackError {
                                            kind: PlaybackErrorKind::Corrupt,
                                            detail,
                                        }));
                                        break 'tracks;
                                    }
                                    &mut raised
                                }
                                None => &mut paced,
                            }
                        }
                        None => converted,
                    };
                    deliver!(
                        ready,
                        left_ms(&info, begun_at, taken, speed),
                        held_of(&info, self.params.next.hold_ms())
                    );
                }
                if last {
                    break;
                }
            }
            // (A song that was over before the end of the song before it had come all
            // the way under it: the rest of that end, behind the song.)
            if !carry.is_empty() {
                let mut rest = std::mem::take(&mut carry);
                tail_out!(&mut rest);
            }
            // A track that opened and gave nothing from its beginning to its end (its
            // audio file was cut off before it, or nothing in it can be read) cannot
            // be played, and is told as such. Passed over without a word it would be
            // opened again and again where it follows itself (repeated), without a
            // frame that could fill the ring and hold this thread up.
            if taken == 0 && start_ms == 0 {
                self.send(fail(PlaybackError {
                    kind: PlaybackErrorKind::Corrupt,
                    detail: "no audio in it".into(),
                }));
                break 'tracks;
            }
            let next = match followed.take() {
                Some(next) => next,
                None => self.wait_next(),
            };
            let mut mix_ms = next.as_ref().map_or(0, |next| next.crossfade_ms);
            // A song that is not open when the ring runs low is not mixed in: the end
            // of this one, which is held back for it, is played as it is, and the song
            // follows whenever it opens. (Opened by this thread with that end in its
            // hands, a drive that had to spin up silenced the end of the song for as
            // long as it took.)
            if mix_ms > 0
                && opened.is_none()
                && let Some(next) = &next
                && !self.opens_in_time(next)
            {
                mix_ms = 0;
            }
            // The end of a song that is mixed with the next one is whole as it is: what
            // the speakers still held of it would come under the beginning of the next
            // song, as long before that end as the two overlap. (So the last couple of
            // milliseconds of its sound are not heard: they would lie where the song
            // has faded to nothing.)
            if mix_ms > 0 {
                speakers = None;
            }
            // Nothing follows: the feed ends with this song, and the song with what
            // its speakers still give of it.
            if next.is_none()
                && let Some(mut last) = speakers.take()
            {
                let mut tail = Vec::new();
                last.finish(&mut tail);
                for sample in &mut tail {
                    *sample *= gain_now;
                }
                tail_out!(&mut tail);
            }
            // At another speed, the end of the song where it is mixed with the next
            // one or nothing follows: what the rate conversion in front of the pacer
            // still holds, what the pacer holds, and what the conversion after it
            // holds. (Into a song that follows without a gap the pacer goes on.)
            // (And where the song was shorter than the fade from the one before: its
            // end has to be whole before what is left of that fade, below.)
            if (mix_ms > 0 || next.is_none() || mixing.is_some())
                && let Some(mut pacer) = pacer.take()
            {
                paced.clear();
                if let Some(mut old) = resampler.take() {
                    resampled.clear();
                    if old.flush(&mut resampled).is_ok() {
                        pacer.process(&resampled, &mut paced);
                    }
                }
                pacer.finish(&mut paced);
                let ready = match raiser.take() {
                    Some(mut raiser) => {
                        raised.clear();
                        if raiser.process(&paced, &mut raised).is_err()
                            || raiser.flush(&mut raised).is_err()
                        {
                            raised.clear();
                        }
                        &mut raised
                    }
                    None => &mut paced,
                };
                // (Held back by the fade of the song that was taken above, not by
                // what the slot says now: that is about the song after it.)
                deliver!(ready, Some(0), held_of(&info, mix_ms));
            }
            // A track that ended before the end of the one before it had faded out
            // under it (a track shorter than the fade, or one that broke off): what
            // was held back of it comes first, as it was mixed, and then the rest of
            // that end, fading as it was going to. Nothing of so short a track is
            // left to be mixed with the next one.
            if let Some((tail, mut done)) = mixing.take() {
                // The end of this track with what the rate conversion still holds of
                // it (mixed with the fade as the rest was): a converter kept for the
                // next track would give that after the rest of the fade.
                if let Some(mut old) = resampler.take().filter(|_| !pacing) {
                    resampled.clear();
                    if old.flush(&mut resampled).is_ok() {
                        mix_in(&tail, &mut done, &mut resampled);
                        held.extend(resampled.iter());
                    }
                }
                release_held!();
                released = rest_of(&tail, done);
                // (Frames that did not come through the rate conversion: where the
                // next track begins is counted from behind them.)
                chain_base += (released.len() / 2) as u64;
                stages!(&mut released);
            }
            // What was held back of this track: mixed into the beginning of the next
            // one, or, where that is not to be mixed in (or nothing follows), played
            // as it is.
            if mix_ms > 0 && !held.is_empty() {
                // The end is complete only with what the rate conversion still holds;
                // the next track begins with a converter of its own.
                if let Some(mut old) = resampler.take() {
                    resampled.clear();
                    if old.flush(&mut resampled).is_ok() {
                        held.extend(resampled.iter());
                    }
                }
                let keep = frames_of(mix_ms, out_rate) * 2;
                if held.len() > keep {
                    released.clear();
                    released.extend(held.drain(..held.len() - keep));
                    stages!(&mut released);
                }
                mixing = Some((held.drain(..).collect(), 0));
            } else {
                release_held!();
            }
            match next {
                Some(next) => {
                    req = next;
                    start_ms = 0;
                }
                None => break 'tracks,
            }
        }

        // A feed that ends where a track could not be opened or read: the end of the
        // track before it that was to be mixed with it, and what was held back of the
        // one that was playing, are played as they are.
        // (In the order they are in time: what was held back was mixed with the
        // beginning of that end.)
        // And what the speakers still give of the song that was playing (they are
        // still there only on this way out: at the end of a feed's last song they
        // were let go above), behind what was held back of it.
        if let Some(mut last) = speakers.take() {
            let mut tail = Vec::new();
            last.finish(&mut tail);
            for sample in &mut tail {
                *sample *= gain_now;
            }
            tail_out!(&mut tail);
        }
        // What the pacer holds, and the converters around it: of the song that broke
        // off, or of the song before one that could not be opened (into which the
        // pacer went on). It lies behind what was held back of that song, and under
        // it the end of the song before goes on fading where it still does: the way
        // the end of a song goes that is over before that fade is (in the loop).
        if let Some(mut pacer) = pacer.take() {
            paced.clear();
            if let Some(mut old) = resampler.take() {
                resampled.clear();
                if old.flush(&mut resampled).is_ok() {
                    pacer.process(&resampled, &mut paced);
                }
            }
            pacer.finish(&mut paced);
            let ready = match raiser.take() {
                Some(mut raiser) => {
                    raised.clear();
                    if raiser.process(&paced, &mut raised).is_err()
                        || raiser.flush(&mut raised).is_err()
                    {
                        raised.clear();
                    }
                    &mut raised
                }
                None => &mut paced,
            };
            deliver!(ready, Some(0), 0);
        }
        // (At another speed the converter stands before the pacer, at a rate of its
        // own: what it still holds is not at the output's rate, and was given to the
        // pacer above.)
        resampled.clear();
        if let Some(mut rs) = resampler.take().filter(|_| !pacing)
            && rs.flush(&mut resampled).is_err()
        {
            resampled.clear();
        }
        // What the rate conversion still held of a song that broke off is the end of
        // what there is of it: in its place behind what was held back, mixed with the
        // fade like the rest. Only then what is left of that fade (all of the end of
        // the song before, as it is, where the song that was to be mixed with it
        // never gave a frame). Written the other way round, a piece of the broken
        // song was heard after the song before it had faded to nothing.
        if let Some((tail, mut done)) = mixing.take() {
            mix_in(&tail, &mut done, &mut resampled);
            held.extend(resampled.iter());
            release_held!();
            released = rest_of(&tail, done);
            stages!(&mut released);
        } else {
            release_held!();
            if !resampled.is_empty() {
                stages!(&mut resampled);
            }
        }
        // What the room's correction still holds of the music: a response whose peak
        // lies late (linear phase) lets the last of it out only that much later. (Its
        // ringing after that ends with the music, as a room's would not.)
        if room_delay > 0 {
            let mut quiet = vec![0.0f32; room_delay as usize * 2];
            stages!(&mut quiet);
        }
        match self.push_limiter_tail(&mut limiter, &mut limited) {
            Some(frames) => written += frames,
            None => return false,
        }
        self.written.store(written, Ordering::Relaxed);
        true
    }
}

/// The longest crossfade a track is asked to be mixed in with (the setting goes no
/// further: `app::settings::MAX_CROSSFADE_SECS`). As much of a track's end is held back
/// while it is not known yet what follows it; a longer crossfade than this, announced
/// only after the track's end was decoded, would be cut to this.
pub const LONGEST_CROSSFADE_MS: u32 = 12_000;

/// How much earlier than a crossfade's length before a track's end the holding back
/// of that end begins: what is still on its way through the rate conversion and the
/// pacer by then, and a length that is not quite what the file says, are far less.
const HOLD_AHEAD_MS: u64 = 2000;

/// How many milliseconds of a track are still to be heard when `taken` of its frames
/// have been decoded from frame `begun_at` on, at `speed` times its own speed. `None`
/// when the track's length is not known.
/// How much of the end of a track is held back for the track that follows, where
/// `hold_ms` is asked for: nothing of a DSD track, whose last frames are made with the
/// next track's first ones.
fn held_of(info: &SourceInfo, hold_ms: u32) -> u32 {
    match info.dsd_rate {
        None => hold_ms,
        Some(_) => 0,
    }
}

fn left_ms(info: &SourceInfo, begun_at: u64, taken: u64, speed: f32) -> Option<u64> {
    let left = info
        .total_frames?
        .saturating_sub(begun_at.saturating_add(taken));
    let ms = left.saturating_mul(1000) / u64::from(info.sample_rate.max(1));
    // (Faster, the same music takes less time; never counted as more than twice
    // what it is, so that the end is not missed for a speed that is no speed.)
    let speed = if speed.is_finite() {
        speed.clamp(0.5, 4.0)
    } else {
        1.0
    };
    Some((ms as f64 / f64::from(speed)) as u64)
}

/// How many frames `ms` milliseconds are at `rate`.
fn frames_of(ms: u32, rate: u32) -> usize {
    (u64::from(ms) * u64::from(rate) / 1000) as usize
}

/// The gains of a crossfade at frame `at` of `total`: for what ends, and for what
/// begins. Of equal power: two pieces of music that have nothing to do with each other
/// are as loud together, all the way through, as either is alone.
fn crossfade_gains(at: usize, total: usize) -> (f32, f32) {
    let turn = (at as f32 + 0.5) / total.max(1) as f32 * std::f32::consts::FRAC_PI_2;
    (turn.cos(), turn.sin())
}

/// Mixes the end of the track before (`tail`, stereo, of which `done` frames are mixed
/// already) into the beginning of the track that follows it (`head`, stereo): the one
/// fades out while the other fades in. `done` moves on by the frames that were mixed.
fn mix_in(tail: &[f32], done: &mut usize, head: &mut [f32]) {
    let total = tail.len() / 2;
    for frame in head.as_chunks_mut::<2>().0 {
        if *done >= total {
            break;
        }
        let (ending, beginning) = crossfade_gains(*done, total);
        frame[0] = frame[0] * beginning + tail[*done * 2] * ending;
        frame[1] = frame[1] * beginning + tail[*done * 2 + 1] * ending;
        *done += 1;
    }
}

/// What is left of the end of a track when nothing more is mixed with it: as it is
/// where nothing was mixed with it yet (the track that was to follow never came), and
/// else fading out as it was going to (that track was shorter than the fade).
fn rest_of(tail: &[f32], done: usize) -> Vec<f32> {
    let total = tail.len() / 2;
    let mut rest = tail[(done * 2).min(tail.len())..].to_vec();
    if done > 0 {
        for (i, frame) in rest.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let (ending, _) = crossfade_gains(done + i, total);
            frame[0] *= ending;
            frame[1] *= ending;
        }
    }
    rest
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    fn fixture(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    fn params(item_id: u64, events: Sender<FeedEvent>) -> FeedParams {
        FeedParams {
            epoch: 7,
            out_rate: 44_100,
            first: TrackRequest {
                item_id,
                track_id: 3,
                path: fixture("gap_a.wav"),
                replaygain: ReplayGainTags::default(),
                crossfade_ms: 0,
            },
            start_ms: 0,
            next: {
                let slot = NextSlot::new();
                slot.set(NextTrack::End);
                slot
            },
            rg: RgShared::new(ReplayGainSettings::default()),
            limited: Arc::new(AtomicU64::new(0)),
            eq: EqShared::new(Default::default()),
            crossfeed: Arc::new(AtomicU8::new(0)),
            peq: PeqShared::new(None),
            speed: 1.0,
            filter: Default::default(),
            room: None,
            spatial: false,
            kept: Arc::default(),
            events,
            memory: false,
        }
    }

    fn collect(rx: &std::sync::mpsc::Receiver<FeedEvent>) -> Vec<FeedEvent> {
        let mut events = Vec::new();
        while let Ok(event) = rx.recv_timeout(Duration::from_secs(10)) {
            let last = matches!(event, FeedEvent::Finished { .. });
            events.push(event);
            if last {
                break;
            }
        }
        events
    }

    /// A panic inside the decoder must end the feed like any other failure: the track is
    /// reported as failed and the feed as finished, so the player moves on.
    #[test]
    fn decoder_panic_is_reported_as_a_failed_track() {
        let (tx, rx) = channel();
        let mut feed = FeedHandle::spawn(params(TEST_PANIC_ITEM, tx)).expect("spawn");
        let _consumer = feed.take_consumer();
        let events = collect(&rx);
        assert!(
            events.iter().any(|e| matches!(
                e,
                FeedEvent::TrackFailed {
                    epoch: 7,
                    item_id: TEST_PANIC_ITEM,
                    track_id: 3,
                    error,
                } if error.kind == PlaybackErrorKind::Corrupt
            )),
            "{events:?}"
        );
        assert!(matches!(
            events.last(),
            Some(FeedEvent::Finished { epoch: 7, .. })
        ));
        assert!(feed.is_finished());
    }

    /// Memory playback: a track that is in memory plays to its end although its file
    /// is emptied underneath it. Without memory playback the same thing cuts it short
    /// (the second half of this test), which is what makes the first half meaningful.
    #[test]
    fn a_track_in_memory_does_not_need_its_file_any_more() {
        fn frames_after_emptying_the_second_file(memory: bool) -> u64 {
            let dir = tempfile::tempdir().expect("tempdir");
            let (a, b) = (dir.path().join("a.wav"), dir.path().join("b.wav"));
            std::fs::copy(fixture("gap_a.wav"), &a).expect("copy");
            std::fs::copy(fixture("gap_b.wav"), &b).expect("copy");
            let (tx, rx) = channel();
            let mut p = params(1, tx);
            p.memory = memory;
            p.first.path = a;
            p.next = NextSlot::new();
            // Nothing of the second track is held back for a crossfade until this test
            // has said below that nothing follows it: on a busy machine that was late
            // enough for the whole track to be decoded before its file was emptied.
            p.next.set_longest_fade(0);
            p.next.set(NextTrack::Track(TrackRequest {
                item_id: 2,
                track_id: 4,
                path: b.clone(),
                replaygain: ReplayGainTags::default(),
                crossfade_ms: 0,
            }));
            let next = p.next.clone();
            let mut feed = FeedHandle::spawn(p).expect("spawn");
            let mut consumer = feed.take_consumer().expect("consumer").consumer;
            // The ring holds the first track exactly, so the decode thread opens the
            // second one right away and then waits for room.
            let mut events = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !events
                .iter()
                .any(|e| matches!(e, FeedEvent::TrackStarted { item_id: 2, .. }))
            {
                assert!(Instant::now() < deadline, "second track never opened");
                if let Ok(event) = rx.recv_timeout(Duration::from_millis(50)) {
                    events.push(event);
                }
            }
            next.set(NextTrack::End);
            // Time for the loader to read 176 kB (it started when the track was opened).
            std::thread::sleep(Duration::from_millis(300));
            std::fs::File::create(&b).expect("truncate");
            let mut read = 0u64;
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let available = consumer.slots();
                if available > 0 {
                    consumer.read_chunk(available).expect("chunk").commit_all();
                    read += available as u64;
                } else if feed.is_finished() && consumer.slots() == 0 {
                    break;
                }
                assert!(Instant::now() < deadline, "feed never finished");
                std::thread::sleep(Duration::from_millis(1));
            }
            read / 2
        }
        assert_eq!(frames_after_emptying_the_second_file(true), 88_200);
        assert!(frames_after_emptying_the_second_file(false) < 88_200);
    }

    /// Memory playback must not let the next file hold up the one that is playing: the
    /// next "file" here is a FIFO, whose open blocks for ever (a stand-in for a drive
    /// that does not answer). The track in front of it still plays to its end.
    #[cfg(unix)]
    #[test]
    fn a_next_file_that_never_opens_does_not_stall_the_playing_track() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Three seconds of audio, so that the look-ahead certainly starts mid-track.
        let long = dir.path().join("long.wav");
        let frames: u32 = 44_100 * 3;
        write_long(&long, frames);
        let stuck = dir.path().join("stuck.wav");
        let made = std::process::Command::new("mkfifo")
            .arg(&stuck)
            .status()
            .expect("mkfifo runs");
        assert!(made.success());

        let (tx, rx) = channel();
        let mut p = params(1, tx);
        p.memory = true;
        p.first.path = long;
        p.next = NextSlot::new();
        p.next.set(NextTrack::Track(TrackRequest {
            item_id: 2,
            track_id: 4,
            path: stuck,
            replaygain: ReplayGainTags::default(),
            crossfade_ms: 0,
        }));
        let next = p.next.clone();
        let mut feed = FeedHandle::spawn(p).expect("spawn");
        let mut consumer = feed.take_consumer().expect("consumer").consumer;
        // Read at about four times real time; the look-ahead (every 250 ms) is tried
        // several times while the track is being decoded.
        let mut read = 0u64;
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut ended = false;
        loop {
            let available = consumer.slots().min(2 * 1764);
            if available > 0 {
                consumer.read_chunk(available).expect("chunk").commit_all();
                read += available as u64;
            } else if feed.is_finished() && consumer.slots() == 0 {
                break;
            }
            // Before the track is over the controller withdraws the stuck file, as the
            // player does when the queue changes; otherwise the decode thread would go
            // on to open it, which is the stall watchdog's business, not this test's.
            if !ended && read / 2 >= u64::from(frames) * 2 / 3 {
                next.set(NextTrack::End);
                ended = true;
            }
            assert!(
                Instant::now() < deadline,
                "the playing track stalled after {} of {frames} frames",
                read / 2
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(read / 2, u64::from(frames));
        let events = collect(&rx);
        assert!(matches!(events.last(), Some(FeedEvent::Finished { .. })));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, FeedEvent::TrackFailed { .. }))
        );
    }

    /// A song of `frames` frames, no two in a row alike.
    fn write_long(to: &std::path::Path, frames: u32) {
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + frames * 4).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&44_100u32.to_le_bytes());
        wav.extend_from_slice(&(44_100u32 * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(frames * 4).to_le_bytes());
        for frame in 0..frames {
            let sample = (frame % 16_000) as i16;
            wav.extend_from_slice(&sample.to_le_bytes());
            wav.extend_from_slice(&(-sample).to_le_bytes());
        }
        std::fs::write(to, wav).expect("write");
    }

    /// The first song of these tests, mixed for 300 ms with the one at `next`, read as
    /// fast as it is decoded until the feed has ended or `frames` have come. Returns
    /// the samples and where each song began.
    fn mixed_with(next: PathBuf, frames: usize) -> (Vec<f32>, Vec<(u64, u64)>) {
        mixed(fixture("gap_a.wav"), next, frames, usize::MAX)
    }

    /// [`mixed_with`] for the song at `first`, of which `at_once` samples are read every
    /// millisecond.
    fn mixed(
        first: PathBuf,
        next: PathBuf,
        frames: usize,
        at_once: usize,
    ) -> (Vec<f32>, Vec<(u64, u64)>) {
        let (tx, rx) = channel();
        let mut p = params(1, tx);
        p.first.path = first;
        p.next = NextSlot::new();
        assert!(p.next.set_after_and_then(
            1,
            NextTrack::Track(TrackRequest {
                item_id: 2,
                track_id: 4,
                path: next,
                replaygain: ReplayGainTags::default(),
                crossfade_ms: 300,
            }),
            NextTrack::End,
        ));
        let mut feed = FeedHandle::spawn(p).expect("spawn");
        let mut consumer = feed.take_consumer().expect("consumer").consumer;
        let mut pcm = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        while pcm.len() < frames * 2 {
            let available = consumer.slots().min(at_once);
            if available > 0 {
                let chunk = consumer.read_chunk(available).expect("chunk");
                let (a, b) = chunk.as_slices();
                pcm.extend_from_slice(a);
                pcm.extend_from_slice(b);
                chunk.commit_all();
            } else if feed.is_finished() && consumer.slots() == 0 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "nothing came after {} frames",
                pcm.len() / 2
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let started = rx
            .try_iter()
            .filter_map(|event| match event {
                FeedEvent::TrackStarted {
                    item_id, at_frame, ..
                } => Some((item_id, at_frame)),
                _ => None,
            })
            .collect();
        (pcm, started)
    }

    fn samples_of(name: &str) -> Vec<f32> {
        samples_at(&fixture(name))
    }

    fn samples_at(path: &std::path::Path) -> Vec<f32> {
        let mut dec = TrackDecoder::open(path).expect("fixture opens");
        let (mut all, mut buf) = (Vec::new(), Vec::new());
        while dec.next(&mut buf).expect("fixture decodes") {
            all.extend_from_slice(&buf);
        }
        all
    }

    /// The same where the next song is one of a media server that did not answer when it
    /// was opened ahead, and takes the connection and says nothing when its turn comes.
    /// (Only a file's failure was told apart from a song that is open: the song of a
    /// server was asked for on the decode thread, with the end of this one in its
    /// hands.)
    #[test]
    fn the_end_of_a_song_is_heard_while_the_server_of_the_next_one_does_not_answer() {
        let server = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("a port");
        let address = server.local_addr().expect("its address");
        let (tx, asked) = channel();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for (number, stream) in server.incoming().enumerate() {
                let Ok(stream) = stream else { return };
                // (What is refused is closed without an answer.)
                if number > 0 {
                    held.push(stream);
                }
                if tx.send(number).is_err() {
                    return;
                }
            }
        });
        let dir = tempfile::tempdir().expect("tempdir");
        let long = dir.path().join("long.wav");
        write_long(&long, 44_100 * 3);
        let song = samples_at(&long);
        let mut limiter = PeakLimiter::new(44_100);
        limiter.process(&[0.0; 8_820], &mut Vec::new());
        let heard = song.len() - 2 * limiter.held_frames() as usize;
        let since = Instant::now();
        // (At about four times real time: the server is asked ahead, in the middle of
        // the song.)
        let next = format!("http://{address}/next.wav").into();
        let (pcm, started) = mixed(long, next, heard / 2, 2 * 176);
        assert!(pcm[..heard] == song[..heard], "the whole song as it is");
        assert_eq!(started, vec![(1, 0)]);
        // (A server that says nothing is given up after ten seconds.)
        assert!(
            since.elapsed() < Duration::from_secs(8),
            "it was waited for"
        );
        assert_eq!(asked.try_iter().take(2).count(), 2, "asked ahead and again");
    }

    /// The end of a song that is held to be mixed with the next one is let go when the
    /// next file does not open: here a FIFO, whose open blocks for ever. (The decode
    /// thread once opened that file itself with the end in its hands: the music
    /// stopped a crossfade's length before the song's end, for as long as the drive or
    /// the share took to answer, and those seconds were never heard when it did not.)
    #[cfg(unix)]
    #[test]
    fn the_end_of_a_song_is_heard_while_the_song_to_mix_it_with_does_not_open() {
        let dir = tempfile::tempdir().expect("tempdir");
        let stuck = dir.path().join("stuck.wav");
        let made = std::process::Command::new("mkfifo")
            .arg(&stuck)
            .status()
            .expect("mkfifo runs");
        assert!(made.success());
        // (The last millisecond and a half is in the peak limiter, which looks ahead: it
        // comes out with whatever follows, or at the end of the feed.)
        let mut limiter = PeakLimiter::new(44_100);
        limiter.process(&[0.0; 8_820], &mut Vec::new());
        let heard = 44_100 - limiter.held_frames() as usize;
        let (pcm, started) = mixed_with(stuck, heard);
        let song = samples_of("gap_a.wav");
        assert!(pcm == song[..heard * 2], "the whole song as it is");
        assert_eq!(started, vec![(1, 0)]);
    }

    /// A next file that opens too late to be mixed in follows without a fade, right
    /// behind the end of the song; one that takes a moment is mixed in as asked.
    #[test]
    fn a_song_that_opens_late_follows_without_a_fade() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (a, b) = (samples_of("gap_a.wav"), samples_of("gap_b.wav"));
        let late = dir.path().join(format!("{TEST_OPENS_AFTER}1500.wav"));
        std::fs::copy(fixture("gap_b.wav"), &late).expect("copy");
        let (pcm, started) = mixed_with(late, usize::MAX / 2);
        assert_eq!(started, vec![(1, 0), (2, 44_100)]);
        assert!(pcm == [a, b].concat(), "the one song and then the other");

        let soon = dir.path().join(format!("{TEST_OPENS_AFTER}50.wav"));
        std::fs::copy(fixture("gap_b.wav"), &soon).expect("copy");
        let (pcm, started) = mixed_with(soon, usize::MAX / 2);
        let fade = frames_of(300, 44_100) as u64;
        assert_eq!(started, vec![(1, 0), (2, 44_100 - fade)]);
        assert_eq!(pcm.len() as u64 / 2, 2 * 44_100 - fade);
    }

    /// The reader is slower than the decoder: everything still arrives, in order, although
    /// the decode thread now waits for room instead of trickling frames in.
    #[test]
    fn slow_reader_receives_every_frame() {
        let (tx, rx) = channel();
        let mut feed = FeedHandle::spawn(params(1, tx)).expect("spawn");
        let mut consumer = feed.take_consumer().expect("consumer").consumer;
        let mut read: u64 = 0;
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let available = consumer.slots();
            if available > 0 {
                let chunk = consumer.read_chunk(available).expect("chunk");
                read += available as u64;
                chunk.commit_all();
            } else if feed.is_finished() && consumer.slots() == 0 {
                break;
            }
            assert!(Instant::now() < deadline, "feed never finished");
            std::thread::sleep(Duration::from_millis(1));
        }
        let total = collect(&rx)
            .iter()
            .find_map(|e| match e {
                FeedEvent::Finished { total_frames, .. } => Some(*total_frames),
                _ => None,
            })
            .expect("finished event");
        assert_eq!(read, total * 2);
        assert!(total > 0);
    }

    /// Three songs of a second each, each mixed into the one before it for a tenth of
    /// a second, read as fast as they are decoded; what follows a song is announced
    /// `late` after the song has started, as the player announces it when it hears of
    /// the start (of the first song too, after it was announced as the feed started).
    /// With no `late`, the second and the third song are announced as the feed is
    /// started and nothing is said after that.
    /// Returns the samples and where each song began.
    fn three_crossfaded_songs_announced(late: Option<Duration>) -> (Vec<f32>, Vec<(u64, u64)>) {
        let song = |item_id: u64, name: &str| TrackRequest {
            item_id,
            track_id: item_id as TrackId,
            path: fixture(name),
            replaygain: ReplayGainTags::default(),
            crossfade_ms: 100,
        };
        let (tx, rx) = channel();
        let mut p = params(1, tx);
        // (What follows the first song is announced as the feed is started.)
        p.next = NextSlot::new();
        match late {
            Some(_) => p.next.set(NextTrack::Track(song(2, "gap_b.wav"))),
            None => assert!(p.next.set_after_and_then(
                1,
                NextTrack::Track(song(2, "gap_b.wav")),
                NextTrack::Track(song(3, "gap_a.wav")),
            )),
        }
        let next = p.next.clone();
        let mut feed = FeedHandle::spawn(p).expect("spawn");
        let mut consumer = feed.take_consumer().expect("consumer").consumer;
        let mut pcm = Vec::new();
        let mut started = Vec::new();
        let mut due: Vec<(Instant, u64, NextTrack)> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let available = consumer.slots();
            if available > 0 {
                let chunk = consumer.read_chunk(available).expect("chunk");
                let (a, b) = chunk.as_slices();
                pcm.extend_from_slice(a);
                pcm.extend_from_slice(b);
                chunk.commit_all();
            } else if feed.is_finished() && consumer.slots() == 0 {
                break;
            }
            while let Ok(event) = rx.try_recv() {
                if let FeedEvent::TrackStarted {
                    item_id, at_frame, ..
                } = event
                {
                    started.push((item_id, at_frame));
                    let follows = match item_id {
                        1 => NextTrack::Track(song(2, "gap_b.wav")),
                        2 => NextTrack::Track(song(3, "gap_a.wav")),
                        _ => NextTrack::End,
                    };
                    if let Some(late) = late {
                        due.push((Instant::now() + late, item_id, follows));
                    }
                }
            }
            while due.first().is_some_and(|(at, ..)| Instant::now() >= *at) {
                let (_, item_id, follows) = due.remove(0);
                next.set_after(item_id, follows);
            }
            assert!(Instant::now() < deadline, "feed never finished");
            std::thread::sleep(Duration::from_millis(1));
        }
        (pcm, started)
    }

    /// The controller says what follows a song only when it has heard that the song
    /// started; a short song may be decoded to its end by then (the ring has room for
    /// a second, and decoding is far faster than playing). Its end is still mixed with
    /// the song that follows, for as long as was asked and sample for sample as when
    /// the announcement comes at once: nothing of it has gone by before it is known
    /// what follows. (Once the decode thread took what it had decoded before the
    /// announcement as not to be mixed: a crossfade was cut short, or left out, by
    /// however late the announcement came. A test of three one-second songs failed
    /// that way on a busy CI machine.)
    ///
    /// And no song is played twice: by the time the controller says what follows the
    /// first song (again, having heard of its start), the decode thread is at the
    /// second one. (Once that was taken for what follows the second song. The player
    /// saw a song begin that the queue did not have there and started the feed anew:
    /// a test of the player failed that way on a CI machine.)
    #[test]
    fn a_late_announcement_does_not_cut_the_crossfade_short_or_repeat_a_song() {
        let fade = frames_of(100, 44_100) as u64;
        let begins = vec![(1, 0), (2, 44_100 - fade), (3, 2 * (44_100 - fade))];
        let (at_once, started) = three_crossfaded_songs_announced(Some(Duration::ZERO));
        assert_eq!(started, begins);
        assert_eq!(at_once.len() as u64 / 2, 3 * 44_100 - 2 * fade);
        // Fifty milliseconds: several times what a second of audio takes to decode.
        let (late, started) = three_crossfaded_songs_announced(Some(Duration::from_millis(50)));
        assert_eq!(started, begins, "each song begins where the mix begins");
        assert_eq!(
            late.len() as u64 / 2,
            3 * 44_100 - 2 * fade,
            "shorter than the three by what they share"
        );
        assert!(late == at_once, "the same samples as announced at once");
    }

    /// A song that was said to follow the next one follows it without the controller
    /// saying anything when that one starts: the decode thread knows what follows a
    /// song as it begins it, and does not hold the song back for an answer. (Told
    /// only when the controller had heard of each start, a short song gave the ring
    /// nothing until then; here, with nothing said at all, the feed ended after the
    /// second song.) The samples are those of songs announced one by one.
    #[test]
    fn a_song_said_ahead_follows_without_the_controller_saying_it_again() {
        let fade = frames_of(100, 44_100) as u64;
        let (one_by_one, _) = three_crossfaded_songs_announced(Some(Duration::ZERO));
        let (ahead, started) = three_crossfaded_songs_announced(None);
        assert_eq!(
            started,
            vec![(1, 0), (2, 44_100 - fade), (3, 2 * (44_100 - fade))],
            "the third song follows in the same feed"
        );
        assert!(
            ahead == one_by_one,
            "the same samples as announced one by one"
        );
    }

    /// Two songs a second long each, played at another speed, the second mixed over
    /// the end of the first for 200 ms; what follows the second is said with it
    /// (`then`) and nothing is said after that. Returns the samples and where each
    /// song began.
    fn two_crossfaded_songs_at_another_speed(then: NextTrack) -> (Vec<f32>, Vec<(u64, u64)>) {
        let (tx, rx) = channel();
        let mut p = params(1, tx);
        p.speed = 1.25;
        p.next = NextSlot::new();
        assert!(p.next.set_after_and_then(
            1,
            NextTrack::Track(TrackRequest {
                item_id: 2,
                track_id: 2,
                path: fixture("gap_b.wav"),
                replaygain: ReplayGainTags::default(),
                crossfade_ms: 200,
            }),
            then,
        ));
        let mut feed = FeedHandle::spawn(p).expect("spawn");
        let mut consumer = feed.take_consumer().expect("consumer").consumer;
        let mut pcm = Vec::new();
        let mut started = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let available = consumer.slots();
            if available > 0 {
                let chunk = consumer.read_chunk(available).expect("chunk");
                let (a, b) = chunk.as_slices();
                pcm.extend_from_slice(a);
                pcm.extend_from_slice(b);
                chunk.commit_all();
            } else if feed.is_finished() && consumer.slots() == 0 {
                break;
            }
            while let Ok(event) = rx.try_recv() {
                if let FeedEvent::TrackStarted {
                    item_id, at_frame, ..
                } = event
                {
                    started.push((item_id, at_frame));
                }
            }
            assert!(Instant::now() < deadline, "feed never finished");
            std::thread::sleep(Duration::from_millis(1));
        }
        (pcm, started)
    }

    /// At another speed the end of a song is mixed with the next one for as long as
    /// was said of that next one, whatever was said to follow it in its turn. (What
    /// the pacer still holds of the first song is let out after the decode thread has
    /// taken the second, and how much of it is held back for the mix was read from the
    /// slot there: once the slot could say what follows the second song, that was the
    /// length of the wrong crossfade, none at all where nothing follows, and the first
    /// song played to its end before the second began.)
    #[test]
    fn at_another_speed_a_song_is_mixed_with_the_next_whatever_follows_that() {
        // Nothing known of what follows the second song: the feed waits for an answer
        // at its end, and ends without one.
        let (unknown, begins) = two_crossfaded_songs_at_another_speed(NextTrack::Pending);
        assert_eq!(begins.len(), 2);
        let overlap = frames_of(200, 44_100) as u64;
        let frames = (unknown.len() / 2) as u64;
        // (Each second of a song is four fifths of a second at this speed, less the
        // 200 ms the two share; the pacer is exact to some tens of milliseconds.)
        let expected = 2 * 35_280 - overlap;
        assert!(
            frames.abs_diff(expected) < 2_205,
            "{frames} frames, about {expected} with the songs mixed"
        );
        // Nothing follows it, said ahead: the same mix, to the sample.
        let (ended, begins_ended) = two_crossfaded_songs_at_another_speed(NextTrack::End);
        assert_eq!(
            begins_ended, begins,
            "the second song begins where the mix begins"
        );
        assert_eq!(ended.len(), unknown.len());
        assert!(
            ended == unknown,
            "the same samples whatever follows the second song"
        );
        // A song follows it that is not mixed with it (it could not be opened here:
        // the feed ends where it would begin).
        let (followed, begins_followed) =
            two_crossfaded_songs_at_another_speed(NextTrack::Track(TrackRequest {
                item_id: 3,
                track_id: 3,
                path: fixture("no_such_file.wav"),
                replaygain: ReplayGainTags::default(),
                crossfade_ms: 0,
            }));
        assert_eq!(
            begins_followed[..2],
            begins[..],
            "mixed as long as was said"
        );
        assert!(followed.len() >= unknown.len());
        assert!(
            followed[..unknown.len()] == unknown[..],
            "the same samples up to the end of the second song"
        );
    }

    /// What was said to follow the next track is what follows it from the moment the
    /// decode thread takes it, until the controller says it for that track itself.
    #[test]
    fn what_follows_the_next_track_stands_when_the_decode_thread_takes_it() {
        let song = |item_id: u64, crossfade_ms: u32| {
            NextTrack::Track(TrackRequest {
                item_id,
                track_id: item_id as TrackId,
                path: fixture("gap_a.wav"),
                replaygain: ReplayGainTags::default(),
                crossfade_ms,
            })
        };
        let slot = NextSlot::new();
        slot.begin(1);
        assert!(slot.set_after_and_then(1, song(2, 0), song(3, 700)));
        assert_eq!(slot.hold_ms(), 0, "by the track that is next");
        assert_eq!(slot.take(), song(2, 0));
        assert_eq!(slot.peek(), song(3, 700), "known without being said again");
        assert_eq!(slot.hold_ms(), 700);
        // Said for the track before with another track to follow it than the one the
        // decode thread is at: none of it is taken.
        assert!(!slot.set_after_and_then(1, song(9, 0), NextTrack::End));
        assert_eq!(slot.peek(), song(3, 700));
        // Said for the track the decode thread is at: that stands in its place.
        assert!(slot.set_after_and_then(2, song(4, 0), NextTrack::End));
        assert_eq!(slot.take(), song(4, 0));
        assert_eq!(slot.peek(), NextTrack::End);
        assert_eq!(slot.hold_ms(), 0);
        assert_eq!(slot.take(), NextTrack::End);
        // Said without what follows it, nothing is known of that any more.
        assert!(slot.set_after_and_then(4, song(5, 0), song(6, 0)));
        assert!(slot.set_after(4, song(7, 0)));
        assert_eq!(slot.take(), song(7, 0));
        assert_eq!(slot.peek(), NextTrack::Pending);
        assert_eq!(slot.hold_ms(), LONGEST_CROSSFADE_MS);
        assert!(slot.set_after_and_then(7, song(8, 0), song(9, 0)));
        slot.set(NextTrack::Track(TrackRequest {
            item_id: 5,
            track_id: 5,
            path: fixture("gap_a.wav"),
            replaygain: ReplayGainTags::default(),
            crossfade_ms: 0,
        }));
        assert_eq!(slot.take(), song(5, 0));
        assert_eq!(slot.peek(), NextTrack::Pending);
    }

    /// What was said ahead can be taken back before the controller has heard that the
    /// track started: said again for the track before (the queue changed), what
    /// follows the track the decode thread is at is what is said now. Once the
    /// controller has said it for that track itself, nothing said for the track
    /// before changes it.
    #[test]
    fn what_was_said_ahead_is_taken_back_by_saying_it_again_for_the_track_before() {
        let song = |item_id: u64, crossfade_ms: u32| {
            NextTrack::Track(TrackRequest {
                item_id,
                track_id: item_id as TrackId,
                path: fixture("gap_a.wav"),
                replaygain: ReplayGainTags::default(),
                crossfade_ms,
            })
        };
        let slot = NextSlot::new();
        slot.begin(1);
        // Nothing follows the second track, as the queue stands.
        assert!(slot.set_after_and_then(1, song(2, 0), NextTrack::End));
        assert_eq!(slot.take(), song(2, 0));
        assert_eq!(slot.peek(), NextTrack::End);
        // A third is added before the controller has heard that the second started:
        // it says what follows the first again, and that is refused, but the third is
        // known now.
        assert!(!slot.set_after_and_then(1, song(2, 0), song(3, 500)));
        assert_eq!(slot.told(), (Some(2), song(3, 500), NextTrack::Pending));
        assert_eq!(slot.hold_ms(), 500);
        // And taken away again: nothing follows.
        assert!(!slot.set_after_and_then(1, song(2, 0), NextTrack::End));
        assert_eq!(slot.peek(), NextTrack::End);
        // Where what follows is left open (the radio decides it), the decode thread
        // waits for the answer as it did before anything was said ahead.
        assert!(!slot.set_after_and_then(1, song(2, 0), NextTrack::Pending));
        assert_eq!(slot.peek(), NextTrack::Pending);
        // The controller has heard of the start and says what follows the second
        // track itself: a late word for the first changes that no more.
        assert!(slot.set_after_and_then(2, song(4, 0), NextTrack::End));
        assert!(!slot.set_after_and_then(1, song(2, 0), song(3, 500)));
        assert_eq!(slot.told(), (Some(2), song(4, 0), NextTrack::End));
        // Nor does it when nothing was said ahead but the track itself was spoken of.
        assert_eq!(slot.take(), song(4, 0));
        assert!(slot.set_after(4, NextTrack::End));
        assert!(!slot.set_after_and_then(2, song(4, 0), song(5, 0)));
        assert_eq!(slot.peek(), NextTrack::End);
    }

    /// While nothing is known of what follows a track, as much of it is held back as
    /// a crossfade can be asked for: the longest there is unless the controller says
    /// how long that is as things stand, and nothing with crossfade off.
    #[test]
    fn while_nothing_is_known_no_more_is_held_than_can_be_asked_for() {
        let slot = NextSlot::new();
        slot.begin(1);
        assert_eq!(slot.hold_ms(), LONGEST_CROSSFADE_MS);
        slot.set_longest_fade(4_000);
        assert_eq!(slot.hold_ms(), 4_000);
        slot.set_longest_fade(0);
        assert_eq!(slot.hold_ms(), 0, "crossfade off: nothing is held");
        slot.set_longest_fade(60_000);
        assert_eq!(
            slot.hold_ms(),
            LONGEST_CROSSFADE_MS,
            "no longer than the longest"
        );
        // What is known goes by what was said, whatever the limit.
        slot.set_longest_fade(0);
        assert!(slot.set_after(
            1,
            NextTrack::Track(TrackRequest {
                item_id: 2,
                track_id: 2,
                path: fixture("gap_a.wav"),
                replaygain: ReplayGainTags::default(),
                crossfade_ms: 700,
            })
        ));
        assert_eq!(slot.hold_ms(), 700);
        assert!(slot.set_after(1, NextTrack::End));
        assert_eq!(slot.hold_ms(), 0);
    }

    /// What is said to follow an item is taken only while the decode thread is at
    /// that item.
    #[test]
    fn what_follows_an_item_the_decode_thread_has_left_is_not_taken() {
        let song = |item_id: u64| {
            NextTrack::Track(TrackRequest {
                item_id,
                track_id: item_id as TrackId,
                path: fixture("gap_a.wav"),
                replaygain: ReplayGainTags::default(),
                crossfade_ms: 0,
            })
        };
        let slot = NextSlot::new();
        // Before a feed has the slot, whatever is said stands.
        assert!(slot.set_after(9, song(2)));
        slot.begin(1);
        assert!(slot.set_after(1, song(2)));
        assert_eq!(slot.take(), song(2));
        assert_eq!(slot.peek(), NextTrack::Pending);
        // The decode thread is at item 2 now: what follows item 1 is none of its.
        assert!(!slot.set_after(1, song(2)));
        assert!(!slot.set_after(1, NextTrack::End));
        assert_eq!(slot.peek(), NextTrack::Pending);
        assert!(
            slot.set_after(2, song(2)),
            "the same item again (repeat one)"
        );
        assert_eq!(slot.take(), song(2));
        assert!(slot.set_after(2, NextTrack::End));
        assert_eq!(slot.take(), NextTrack::End);
        // Nothing was taken: it is still at item 2.
        assert!(slot.set_after(2, song(3)));
        assert!(!slot.set_after(3, NextTrack::End));
        // Said without an item, it stands whatever the decode thread is at.
        slot.set(NextTrack::End);
        assert_eq!(slot.peek(), NextTrack::End);
    }

    #[test]
    fn a_crossfade_keeps_the_power_and_ends_where_each_side_is_alone() {
        let (ending, beginning) = crossfade_gains(0, 1000);
        assert!(ending > 0.999 && beginning < 0.002);
        let (ending, beginning) = crossfade_gains(999, 1000);
        assert!(ending < 0.002 && beginning > 0.999);
        for at in [0, 1, 250, 500, 750, 999] {
            let (ending, beginning) = crossfade_gains(at, 1000);
            assert!((ending * ending + beginning * beginning - 1.0).abs() < 1e-5);
        }
        assert_eq!(frames_of(1500, 48_000), 72_000);
        assert_eq!(frames_of(0, 48_000), 0);
    }

    #[test]
    fn the_end_of_a_track_is_mixed_into_the_beginning_of_the_next_block_by_block() {
        // Four frames of an end at 1.0 (left) and -1.0 (right) under a beginning at 0.5.
        let tail = [1.0, -1.0, 1.0, -1.0, 1.0, -1.0, 1.0, -1.0];
        let mut done = 0;
        let mut first = vec![0.5; 4];
        mix_in(&tail, &mut done, &mut first);
        assert_eq!(done, 2);
        let mut second = vec![0.5; 8];
        mix_in(&tail, &mut done, &mut second);
        assert_eq!(done, 4, "no more than the end has");
        for (at, frame) in first.chunks(2).chain(second.chunks(2)).take(4).enumerate() {
            let (ending, beginning) = crossfade_gains(at, 4);
            assert!((frame[0] - (0.5 * beginning + ending)).abs() < 1e-6);
            assert!((frame[1] - (0.5 * beginning - ending)).abs() < 1e-6);
        }
        assert_eq!(
            &second[4..],
            [0.5; 4],
            "past the end, the beginning is itself"
        );
    }

    #[test]
    fn what_is_left_of_an_end_is_itself_or_goes_on_fading() {
        let tail = [1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0];
        // Nothing was mixed with it: the track ends as it does.
        assert_eq!(rest_of(&tail, 0), tail);
        // Half of it was mixed: the other half fades on to nothing.
        let rest = rest_of(&tail, 2);
        assert_eq!(rest.len(), 4);
        assert!((rest[0] - crossfade_gains(2, 4).0).abs() < 1e-6);
        assert!((rest[2] - crossfade_gains(3, 4).0).abs() < 1e-6);
        assert!(rest[2] < rest[0]);
        assert!(rest_of(&tail, 4).is_empty());
    }
    /// How much of a track is still to come: by its length where the file tells it,
    /// by the speed it is played at, and not at all where the length is not known.
    #[test]
    fn what_is_left_of_a_track_is_told_by_its_length_and_the_speed() {
        let info = |total: Option<u64>| SourceInfo {
            sample_rate: 48_000,
            total_frames: total,
            ..TrackDecoder::open(std::path::Path::new(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/gap_a.wav"
            )))
            .expect("fixture")
            .info()
            .clone()
        };
        let minute = info(Some(48_000 * 60));
        assert_eq!(left_ms(&minute, 0, 0, 1.0), Some(60_000));
        assert_eq!(
            left_ms(&minute, 48_000 * 10, 48_000 * 20, 1.0),
            Some(30_000)
        );
        assert_eq!(left_ms(&minute, 0, 48_000 * 30, 2.0), Some(15_000));
        assert_eq!(left_ms(&minute, 0, 48_000 * 30, 0.5), Some(60_000));
        // More decoded than the file said it has: at its end, not far from it.
        assert_eq!(left_ms(&minute, 0, 48_000 * 61, 1.0), Some(0));
        assert_eq!(left_ms(&minute, 0, 0, f32::NAN), Some(60_000));
        assert_eq!(left_ms(&info(None), 0, 0, 1.0), None);
    }
}
