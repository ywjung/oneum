//! Ties feeds, the renderer and the output device together. Owned by the player thread.
use super::PlaybackError;
use super::crossfeed::Crossfeed;
use super::decoder::SourceInfo;
use super::dsp::{ReplayGainSettings, volume_to_gain};
use super::eq::{EqSettings, EqShared};
use super::feed::{FeedEvent, FeedHandle, FeedParams, NextSlot, RgShared, TrackRequest};
use super::output::{self, DeviceHold, OutputError, OutputSettings, OutputSignals, OutputStream};
use super::peq::{PeqProfile, PeqShared};
use super::render::{RenderLink, RenderShared, Renderer, refill_frames, render_pair};
use crate::model::TrackId;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Audio that must be buffered before a new feed is handed to the callback.
const PREBUFFER_SECONDS: f64 = 0.12;
/// A silent stream is stopped after this long so the device and the Mac can sleep.
const IDLE_STOP: Duration = Duration::from_secs(3);
const DEVICE_POLL: Duration = Duration::from_secs(1);
/// Polls in a row that must miss the device before it counts as disconnected.
const DEVICE_MISSING_POLLS: u8 = 2;
/// Longest wait for the device to play out what it has already been given before the
/// stream is closed at the end of a feed (see `Engine::let_tail_play_out`).
const TAIL_MAX: Duration = Duration::from_millis(500);
/// How long the callback is waited for to fade out before a stream that sounds is
/// closed (it runs every few milliseconds; a stream that is not called at all is not
/// waited on for longer).
const FADE_WAIT_MAX: Duration = Duration::from_millis(120);
/// The fade itself, with a little to spare (see the renderer's).
const FADE_OUT: Duration = Duration::from_millis(10);
/// A close this soon after a feed drained is the player reacting to that drain.
const TAIL_WINDOW: Duration = Duration::from_millis(100);
/// How long after a stream was reported lost the list of devices is asked a second
/// time whether its device is still there (see [`loss_in_doubt`]): the list may lag
/// behind a plug that was pulled.
const LOSS_RECHECK: Duration = Duration::from_millis(500);
/// A stream that the system ends for a change of the route this soon after it ended
/// the one before follows it "in a row" (see [`RerouteRow`]). Longer than the player
/// waits before it plays on after such a change, with the time a stream takes to be
/// opened and to be ended again.
const REROUTE_ROW: Duration = Duration::from_secs(10);
/// The most changes of the route in a row that are taken for what they are said to
/// be. Earbuds that connect move the sound once or twice.
const MAX_REROUTES_IN_A_ROW: u32 = 4;

#[derive(Debug, Clone, PartialEq)]
pub enum EngineEvent {
    /// Decode side: this track begins at `at_frame` of feed `epoch`.
    TrackStarted {
        epoch: u16,
        item_id: u64,
        track_id: TrackId,
        at_frame: u64,
        start_ms: u64,
        info: SourceInfo,
        /// What [`Engine::limited_frames`] stood at when the track began.
        limited_before: u64,
    },
    TrackFailed {
        epoch: u16,
        item_id: u64,
        track_id: TrackId,
        error: PlaybackError,
    },
    /// The decode thread finished; the feed is `total_frames` long.
    FeedFinished { epoch: u16, total_frames: u64 },
    /// Everything in feed `epoch` has been played.
    Drained { epoch: u16 },
    /// The output device disappeared. The engine has closed its stream.
    DeviceLost,
    /// The stream must be reopened (format change, or the system default moved to another
    /// device that is still connected). The engine has closed its stream.
    OutputChanged,
    /// The system moved the sound to another output and ended the stream for it (see
    /// `output::SYSTEM_REROUTES`). The engine has closed its stream; a new one plays on
    /// the output the system has chosen. Not at once: the output that was played to
    /// may be gone (headphones pulled out), and then the listener is to be paused,
    /// which the system says on a way of its own that may be the slower one (see the
    /// player's `reroute_settle`).
    OutputRerouted,
}

/// What a stream means whose backend reports its device as gone, or that would not
/// start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Loss {
    /// The device is gone: playing stops there.
    Device,
    /// The system moved the sound elsewhere while the stream was open
    /// ([`EngineEvent::OutputRerouted`]).
    Rerouted,
    /// The stream went stale while nothing played through it (the route changed and
    /// it was not told), or was ended on a device that is still there: a new one is
    /// opened in its place, and plays at once.
    Stale,
}

/// Tells which [`Loss`] it is. `reroutes`: the system moves streams between outputs
/// by itself (`output::SYSTEM_REROUTES`). `present`: whether the output the stream
/// was on is still there, if the system could be asked. `start_failed`: the stream
/// was not reported as gone but would not start, and whether it had run before.
fn loss_of(reroutes: bool, present: Option<bool>, start_failed: Option<bool>) -> Loss {
    // Where a stream is on a device of its own, that device is gone (a chosen device
    // stays lost, also while the list still names it). So it is where the output is
    // no longer there, or cannot be asked about.
    if !reroutes || present != Some(true) {
        return Loss::Device;
    }
    match start_failed {
        None => Loss::Rerouted,
        Some(true) => Loss::Stale,
        // A stream that was only just opened and does not start is an output that
        // does not work: told as such, and not opened again and again.
        Some(false) => Loss::Device,
    }
}

/// The same where the system also ends the streams of a device that stays
/// (`output::ENDS_STREAMS_OF_PRESENT_DEVICES`), for a stream that was reported lost
/// `since` ago; `None`: not to be told yet, the list is to be asked again.
///
/// `listed`: whether the stream's device is among the connected ones, if the system
/// could be asked. `moved`: the system's default, which the stream followed, is another
/// device now. That is what happens when headphones are unplugged, so it counts as
/// that, also while the list still names them: a new stream would play the music on
/// through the speakers.
fn loss_in_doubt(listed: Option<bool>, moved: bool, since: Duration) -> Option<Loss> {
    if listed != Some(true) || moved {
        Some(Loss::Device)
    } else if since < LOSS_RECHECK {
        None
    } else {
        Some(Loss::Stale)
    }
}

/// Streams the system ended "for a change of the route", one soon after the other.
///
/// Where the system routes the sound by itself, a stream that is reported lost while
/// its output is still there is opened anew, and the song plays on. That is right for
/// a change of the route, of which there are one or two when headphones connect. It is
/// not for an output that ends every stream right after it is started (a driver that
/// fails, a device that keeps falling off): the song would be started again and again,
/// silently and without an end. So such ends are counted while they follow each other
/// closely, and one more than [`MAX_REROUTES_IN_A_ROW`] is a lost device, which is
/// what every one of them was before a change of the route was told apart.
#[derive(Debug, Default)]
struct RerouteRow {
    count: u32,
    last: Option<Instant>,
}

impl RerouteRow {
    /// A stream was ended for a change of the route at `now`. False when it is one
    /// too many in a row: the device counts as lost (and the counting begins anew).
    fn another(&mut self, now: Instant) -> bool {
        let follows = self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) < REROUTE_ROW);
        self.count = if follows { self.count + 1 } else { 1 };
        self.last = Some(now);
        if self.count > MAX_REROUTES_IN_A_ROW {
            *self = Self::default();
            return false;
        }
        true
    }
}

enum Sink {
    Closed,
    Device(Box<OutputStream>),
    /// Test/offline mode: the caller owns the [`Renderer`] and pulls audio from it.
    Offline(RenderLink),
}

pub struct Engine {
    shared: Arc<RenderShared>,
    rg: Arc<RgShared>,
    /// Frames whose gain the peak limiter turned down, counted by the decode threads.
    limited: Arc<AtomicU64>,
    eq: Arc<EqShared>,
    crossfeed: Arc<AtomicU8>,
    peq: Arc<PeqShared>,
    /// How fast the feeds started from now on go (see `FeedParams::speed`).
    speed: f32,
    /// The room correction of the feeds started from now on (see `FeedParams::room`).
    room: Option<Arc<super::room::Impulse>>,
    /// Virtual speakers for headphones: for the feeds started after it is set.
    spatial: bool,
    /// The file of the track that plays, while it is in memory (see `KeptFile`).
    kept: Arc<super::source::KeptFile>,
    sink: Sink,
    /// `None` = follow the system default device.
    device_pref: Option<String>,
    feed_tx: Sender<FeedEvent>,
    feed_rx: Receiver<FeedEvent>,
    /// Written by the error callback of the stream that is open now. Replaced with every
    /// new stream so that a late error of an old stream cannot touch the new one.
    signals: Arc<OutputSignals>,
    /// Consecutive device polls that did not find the device.
    device_missing_polls: u8,
    /// Feed whose consumer has been handed to the renderer.
    active: Option<FeedHandle>,
    /// Feed still pre-buffering.
    loading: Option<FeedHandle>,
    last_epoch: u16,
    reported_drain: u16,
    idle_since: Option<Instant>,
    last_device_poll: Instant,
    settings: OutputSettings,
    /// Our claim on the device (exclusive access, changed format) while the settings ask
    /// for one. Outlives the stream when only the rate changes between two tracks, and
    /// is dropped, which puts the device back, whenever the output is really closed.
    hold: Option<DeviceHold>,
    /// Hardware sample format `(bits, is_float)` read when the stream was opened.
    hardware_bits: Option<(u32, bool)>,
    /// When the feed that was playing ran out (cleared when the next one starts).
    drained_at: Option<Instant>,
    /// `(match_sample_rate, exclusive)` the open stream was set up for.
    opened_use: (bool, bool),
    /// Rate the device would not switch to for the stream that is open now.
    refused_rate: Option<u32>,
    /// What an output that does not tell its rates would not run at (see
    /// `output::RATES_ARE_ASKED_FOR`).
    refused: RefusedRates,
    /// Offline engines only: rates a pretend device offers, so that the rate-matching
    /// decisions can be tested without hardware.
    offline_rates: Vec<(u32, u32)>,
    /// Offline engines only: `Some` pretends the output is one the system routes by
    /// itself (as on Android), and says whether it is still there.
    offline_routed: Option<bool>,
    /// Offline engines only: `Some` pretends the system also ends the streams of a
    /// device that stays (as Windows), and says whether the device is still listed.
    offline_listed: Option<bool>,
    /// Offline engines only: `Some` pretends the output does not tell which rates it
    /// runs at (as an iPhone's): the highest rate it does run at, and the rates it
    /// has been asked for, in order.
    offline_asked: Option<(u32, Vec<u32>)>,
    /// Offline engines only: the device the sound is said to go to (`(id, name)`),
    /// which a test may change while the engine runs (see [`Engine::sound_device`]).
    offline_device: Option<Arc<Mutex<(String, String)>>>,
    /// Offline engines only: `Some` pretends the output is a stream that runs on a
    /// device of its own, and says which device the system's default is.
    offline_default: Option<String>,
    /// Offline engines only: counts how often the output was closed (see
    /// [`Engine::count_offline_closes`]).
    offline_closes: Option<Arc<AtomicU64>>,
    /// The stream would not start (see `wake_stream`), and whether it had run before.
    /// Answered in the next poll.
    start_failed: Option<bool>,
    /// When the open stream was reported lost, while it is not yet known whether its
    /// device is gone (see [`loss_in_doubt`]).
    lost_at: Option<Instant>,
    /// The changes of the route that have just followed each other.
    reroutes: RerouteRow,
}

/// The rates an output that does not tell its rates has refused when it was asked
/// for them, and the route the sound went then (`output::current_route`): they are
/// not asked for again while it goes that way, and forgotten when it goes another.
#[derive(Debug, Default)]
struct RefusedRates {
    route: Option<String>,
    rates: Vec<u32>,
}

/// What the output is doing, for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputStatus {
    pub device_name: String,
    pub sample_rate: u32,
    /// Hardware sample format `(bits, is_float)`, when the device tells.
    pub hardware_bits: Option<(u32, bool)>,
    /// This app has exclusive access to the device.
    pub exclusive: bool,
}

/// Whether a feed that is loading has what it is given before it is first played, at
/// an output of `rate` Hz: `PREBUFFER_SECONDS` of audio, or all there will be.
fn prebuffered(feed: &FeedHandle, rate: u32) -> bool {
    feed.is_finished() || feed.written_frames() as f64 >= f64::from(rate) * PREBUFFER_SECONDS
}

impl Engine {
    pub fn new(device_pref: Option<String>, volume: f32, rg: ReplayGainSettings) -> Self {
        let (feed_tx, feed_rx) = channel();
        Self {
            shared: RenderShared::new(volume_to_gain(volume)),
            rg: RgShared::new(rg),
            limited: Arc::new(AtomicU64::new(0)),
            eq: EqShared::new(EqSettings::default()),
            crossfeed: Arc::new(AtomicU8::new(0)),
            speed: 1.0,
            room: None,
            spatial: false,
            kept: Arc::default(),
            peq: PeqShared::new(None),
            sink: Sink::Closed,
            device_pref,
            feed_tx,
            feed_rx,
            signals: OutputSignals::new(),
            device_missing_polls: 0,
            active: None,
            loading: None,
            last_epoch: 0,
            reported_drain: 0,
            idle_since: None,
            last_device_poll: Instant::now(),
            settings: OutputSettings::default(),
            hold: None,
            hardware_bits: None,
            drained_at: None,
            opened_use: (false, false),
            refused_rate: None,
            refused: RefusedRates::default(),
            offline_rates: Vec::new(),
            offline_routed: None,
            offline_listed: None,
            offline_asked: None,
            offline_device: None,
            offline_default: None,
            offline_closes: None,
            start_failed: None,
            lost_at: None,
            reroutes: RerouteRow::default(),
        }
    }

    pub fn output_settings(&self) -> OutputSettings {
        self.settings
    }

    /// Changes how the device is used. Device-related changes take effect at the next
    /// [`Engine::open_output_for`]; memory playback at the next feed.
    pub fn set_output_settings(&mut self, settings: OutputSettings) {
        self.settings = settings;
    }

    /// Reproduces what the backend does when the device announces a format change: the
    /// stream is stopped behind the engine's back and an invalidation is signalled. Used
    /// by `oneum-libtool audio-selftest` to check on a real device that the engine
    /// recovers when such a notification arrives late for a change it made itself.
    pub fn simulate_format_notification(&mut self) {
        if let Sink::Device(stream) = &mut self.sink {
            stream.stop_like_the_backend();
        }
        self.signals.signal_invalidated();
    }

    /// Offline engines: pretend the device has this hardware sample format
    /// (`(bits, is_float)`), so that the dither decisions can be tested without hardware.
    pub fn set_offline_hardware_bits(&mut self, format: Option<(u32, bool)>) {
        self.hardware_bits = format;
        self.shared.set_dither_bits(match format {
            Some((bits, false)) => Some(bits),
            _ => None,
        });
    }

    /// Hardware sample format `(bits, is_float)` of the open output, when known.
    pub fn hardware_bits(&self) -> Option<(u32, bool)> {
        self.hardware_bits
    }

    /// Offline engines: pretend the device offers exactly these rates.
    pub fn set_offline_rates(&mut self, rates: &[u32]) {
        self.offline_rates = rates.iter().map(|r| (*r, *r)).collect();
    }

    /// Offline engines: pretend the output does not tell which rates it can run at
    /// (as an iPhone's: any rate may be asked for, and what comes of it is seen
    /// afterwards) and runs at none above `highest`; `None`: an output that tells, as
    /// an engine starts. Another output each time it is called: nothing is known of
    /// it yet. So that the asking can be tested without a phone.
    pub fn set_offline_asked_output(&mut self, highest: Option<u32>) {
        self.offline_asked = highest.map(|highest| (highest, Vec::new()));
        self.refused = RefusedRates::default();
    }

    /// Offline engines: the rates the pretend output of
    /// [`Engine::set_offline_asked_output`] has been asked for, in order.
    pub fn offline_asked(&self) -> &[u32] {
        self.offline_asked
            .as_ref()
            .map_or(&[], |(_, asked)| asked.as_slice())
    }

    /// Offline engines: pretend the output is one the system routes by itself (as on
    /// Android), which is still there (`Some(true)`) or gone (`Some(false)`) when its
    /// stream is reported lost; `None` (as an engine starts): a device of its own, as
    /// on a desk. So that what follows a lost stream can be tested without a phone.
    pub fn set_offline_routed(&mut self, present: Option<bool>) {
        self.offline_routed = present;
    }

    /// Offline engines: pretend the system also ends the streams of a device that stays
    /// (as Windows does), and that the device is still listed (`Some(true)`) or gone
    /// (`Some(false)`) when its stream is reported lost; `None` (as an engine starts):
    /// only a device that is gone loses its stream.
    pub fn set_offline_listed(&mut self, listed: Option<bool>) {
        self.offline_listed = listed;
    }

    /// Offline engines: counts in `closes` how often the output is closed, after which
    /// a real one is opened anew by whatever plays next (the pretend one stays).
    pub fn count_offline_closes(&mut self, closes: Arc<AtomicU64>) {
        self.offline_closes = Some(closes);
    }

    /// True while the device is claimed (exclusive access or a changed format). Such a
    /// claim should not outlive playback: see [`Engine::close_output`].
    pub fn holds_device(&self) -> bool {
        self.hold.is_some()
    }

    /// Id of the device the next stream will be opened on.
    fn target_device_id(&self) -> Option<String> {
        // A claimed device stays ours until it is released: with exclusive access the
        // system may move its default elsewhere, and following that would be a loop.
        self.hold
            .as_ref()
            .map(|h| h.device_id.clone())
            .or_else(|| self.device_pref.clone())
            .or_else(output::default_output_id)
    }

    /// The rate the device should run at for a track of `source_rate` Hz. `None` when
    /// the device is to be left alone: rate matching is off, the track's rate is not
    /// known, or the device cannot be asked.
    pub fn preferred_rate(&self, source_rate: Option<u32>) -> Option<u32> {
        if !self.settings.match_sample_rate && !self.settings.upsample {
            return None;
        }
        let source = source_rate.filter(|r| *r > 0)?;
        let ranges = match &self.sink {
            Sink::Offline(_) if self.offline_asked.is_some() => vec![(8_000, 768_000)],
            Sink::Offline(_) => self.offline_rates.clone(),
            _ => match &self.hold {
                Some(hold) => hold.rate_ranges(),
                None => output::device_rate_ranges(&self.target_device_id()?),
            },
        };
        // (What an output that does not tell its rates has refused is not wanted of
        // it again: see `open_output_for`.)
        output::wanted_rate(source, &ranges, &self.settings, &self.refused.rates)
    }

    pub fn output_status(&self) -> Option<OutputStatus> {
        match &self.sink {
            Sink::Device(stream) => Some(OutputStatus {
                device_name: stream.device_name.clone(),
                sample_rate: stream.sample_rate(),
                hardware_bits: self.hardware_bits,
                exclusive: self.hold.as_ref().is_some_and(DeviceHold::is_exclusive),
            }),
            _ => None,
        }
    }

    /// Engine without a device: the returned renderer stands in for the output callback.
    pub fn new_offline(sample_rate: u32, volume: f32, rg: ReplayGainSettings) -> (Self, Renderer) {
        let mut engine = Self::new(None, volume, rg);
        let (renderer, link) = render_pair(engine.shared.clone(), sample_rate);
        engine.sink = Sink::Offline(link);
        (engine, renderer)
    }

    /// The signals of the current stream. Tests use this to stand in for the device's
    /// error callback.
    pub fn output_signals(&self) -> Arc<OutputSignals> {
        self.signals.clone()
    }

    pub fn shared(&self) -> &Arc<RenderShared> {
        &self.shared
    }

    fn link_mut(&mut self) -> Option<&mut RenderLink> {
        match &mut self.sink {
            Sink::Closed => None,
            Sink::Device(stream) => Some(&mut stream.link),
            Sink::Offline(link) => Some(link),
        }
    }

    pub fn sample_rate(&self) -> Option<u32> {
        match &self.sink {
            Sink::Closed => None,
            Sink::Device(stream) => Some(stream.sample_rate()),
            Sink::Offline(link) => Some(link.sample_rate),
        }
    }

    pub fn is_output_open(&self) -> bool {
        !matches!(self.sink, Sink::Closed)
    }

    /// `(id, name)` of the device the stream is open on.
    pub fn output_device(&self) -> Option<(&str, &str)> {
        match &self.sink {
            Sink::Device(stream) => Some((&stream.device_id, &stream.device_name)),
            _ => None,
        }
    }

    pub fn device_pref(&self) -> Option<&str> {
        self.device_pref.as_deref()
    }

    /// The device the sound goes to, `(id, name)`: the one the stream is open on, or
    /// else the one a stream would be opened on now (the chosen device, connected or
    /// not, or the system's default). What is heard through it is set for it (see
    /// `playback::sound`). `known`: a device the caller has the name of already, by
    /// its id; while the answer is that device, nobody is asked for its name again.
    /// `None`: there is no output device at all.
    pub fn sound_device(&self, known: Option<(&str, &str)>) -> Option<(String, String)> {
        let id = match &self.sink {
            Sink::Device(stream) => {
                return Some((stream.device_id.clone(), stream.device_name.clone()));
            }
            Sink::Offline(_) => {
                let device = self.offline_device.as_ref()?;
                return Some(match device.lock() {
                    Ok(device) => device.clone(),
                    Err(poisoned) => poisoned.into_inner().clone(),
                });
            }
            Sink::Closed => self.target_device_id()?,
        };
        // (A device whose name is not known yet is asked for it again: it may have
        // been connected since.)
        if let Some((known_id, name)) = known
            && known_id == id
            && !name.is_empty()
        {
            return Some((id, name.to_string()));
        }
        // (A chosen device that is not connected has no name to be asked for: it is
        // known by its id until it is seen.)
        let name = output::device_name_of(&id).unwrap_or_default();
        Some((id, name))
    }

    /// Offline engines only: pretends the sound goes to the device `device` holds
    /// (`(id, name)`), now and whenever it is changed.
    pub fn set_offline_device(&mut self, device: Arc<Mutex<(String, String)>>) {
        self.offline_device = Some(device);
    }

    /// Changes the preferred device. Takes effect at the next [`Engine::open_output`].
    pub fn set_device_pref(&mut self, pref: Option<String>) {
        self.device_pref = pref;
    }

    /// Opens the output stream if it is not open (see [`Engine::open_output_for`]).
    pub fn open_output(&mut self) -> Result<(), OutputError> {
        self.open_output_for(None)
    }

    /// Makes the output ready for a track of `source_rate` Hz: opens the stream if it is
    /// not open, and with rate matching on, reopens it when the device should run at
    /// another rate for this track. Existing feeds are dropped whenever the stream is
    /// (re)opened, because the new one may run at a different sample rate.
    pub fn open_output_for(&mut self, source_rate: Option<u32>) -> Result<(), OutputError> {
        if matches!(self.sink, Sink::Offline(_)) {
            // (The pretend output that does not tell its rates is asked as a real
            // one is, below.)
            if let (Some((highest, asked)), Some(source)) =
                (self.offline_asked.as_mut(), source_rate.filter(|r| *r > 0))
            {
                output::ask_for_rate(
                    source,
                    &[(8_000, 768_000)],
                    &self.settings,
                    &mut self.refused.rates,
                    |rate| {
                        asked.push(rate);
                        rate <= *highest
                    },
                );
            }
            return Ok(());
        }
        if output::RATES_ARE_ASKED_FOR {
            // What one output would not run at says nothing of another: it is
            // forgotten when the sound goes another way than it did then.
            let route = output::current_route();
            if self.refused.route != route {
                self.refused = RefusedRates {
                    route,
                    rates: Vec::new(),
                };
            }
        }
        let target = self.preferred_rate(source_rate);
        let wanted_use = (self.settings.match_sample_rate, self.settings.exclusive);
        if let Sink::Device(stream) = &self.sink {
            // A rate the device refused is not asked for again with every seek.
            let rate_fits = target
                .is_none_or(|rate| rate == stream.sample_rate() || Some(rate) == self.refused_rate);
            if rate_fits && self.opened_use == wanted_use {
                return Ok(());
            }
        }
        // (A track that played to its end has nothing left to fade: its tail is
        // waited for where the stream is closed.)
        if self.drained_at.is_none() {
            self.fade_out_before_closing();
        }
        self.close_stream();
        self.refused_rate = None;
        self.opened_use = wanted_use;
        let device_id = self.target_device_id().ok_or(OutputError::NoDevice)?;
        if !self.settings.touches_device() {
            self.hold = None;
        } else {
            match &mut self.hold {
                Some(hold) => hold.set_exclusive(self.settings.exclusive),
                None => self.hold = DeviceHold::acquire(&device_id, self.settings.exclusive),
            }
        }
        if let (Some(hold), Some(rate)) = (&mut self.hold, target) {
            if !output::RATES_ARE_ASKED_FOR {
                if !hold.apply_rate(rate) {
                    tracing::warn!(rate, "the output device did not switch its sample rate");
                    self.refused_rate = Some(rate);
                }
            } else if let Some(source) = source_rate
                // (A rate can be asked for, and a refusal believed, only while the
                // sound is the app's: not while a call has it.)
                && crate::platform::sound::activate()
            {
                // An output that does not tell its rates: the best rate is asked
                // for, and where the output does not follow, the next best. What it
                // refused is remembered (and so no longer what `preferred_rate`
                // gives): asked for once, not with every stream that is opened.
                let ranges = hold.rate_ranges();
                output::ask_for_rate(
                    source,
                    &ranges,
                    &self.settings,
                    &mut self.refused.rates,
                    |rate| hold.apply_rate(rate),
                );
            }
        }
        let signals = OutputSignals::new();
        let stream =
            match OutputStream::open(Some(&device_id), self.shared.clone(), signals.clone()) {
                Ok(stream) => stream,
                Err(error) => {
                    // Nothing is playing through it: do not keep the device claimed.
                    self.hold = None;
                    return Err(error);
                }
            };
        self.signals = signals;
        // (Like the signals: a start that failed was that of the stream before.)
        self.start_failed = None;
        self.device_missing_polls = 0;
        self.hardware_bits = match &self.hold {
            Some(hold) => hold.hardware_bits(),
            None => output::device_hardware_bits(&device_id),
        }
        // Where the device does not say, a stream of integers is one of that width
        // (Android's, say): what is not passed through untouched is dithered for it.
        .or(stream.integer_bits.map(|bits| (bits, false)));
        // An integer device gets dither for whatever is not passed through untouched.
        self.shared.set_dither_bits(match self.hardware_bits {
            Some((bits, false)) => Some(bits),
            _ => None,
        });
        tracing::info!(
            rate = stream.sample_rate(),
            channels = stream.channels,
            exclusive = self.hold.as_ref().is_some_and(DeviceHold::is_exclusive),
            "output stream opened"
        );
        self.sink = Sink::Device(Box::new(stream));
        self.idle_since = Some(Instant::now());
        Ok(())
    }

    /// Closes the stream but keeps the claim on the device (the stream is about to be
    /// reopened on it).
    fn close_stream(&mut self) {
        self.lost_at = None;
        self.let_tail_play_out();
        self.stop_feeds();
        if matches!(self.sink, Sink::Device(_)) {
            self.sink = Sink::Closed;
            // No callback runs any more: the meter would keep its last reading.
            self.shared.meter().reset();
            self.shared.scope().reset();
            self.shared.set_dither_bits(None);
        }
    }

    /// A feed has "drained" when the callback took its last frame, but the device still
    /// holds that audio for its output latency. Closing the stream right then (to switch
    /// the rate for the next track, or to give the device back at the end of the queue)
    /// would cut the last moments of the track off, so wait them out first.
    fn let_tail_play_out(&mut self) {
        let Some(drained) = self.drained_at.take() else {
            return;
        };
        if drained.elapsed() > TAIL_WINDOW {
            return;
        }
        if let Sink::Device(stream) = &self.sink
            && stream.is_running()
        {
            let seconds =
                f64::from(self.shared.latency_frames()) / f64::from(stream.sample_rate().max(1));
            let tail = Duration::from_secs_f64(seconds.clamp(0.0, TAIL_MAX.as_secs_f64()));
            std::thread::sleep(tail.saturating_sub(drained.elapsed()));
        }
    }

    /// A stream that is closed while it sounds is cut off at whatever level the music
    /// has at that moment: a click, and then the device is set up anew. The callback
    /// is told to stop, which it does with a short fade, and is given the time for
    /// it: to get to it, the fade itself, and what the device still holds of it.
    /// Nothing is waited for when the stream stopped sounding a while ago.
    fn fade_out_before_closing(&mut self) {
        let rate = match &self.sink {
            Sink::Device(stream) if stream.is_running() => stream.sample_rate(),
            Sink::Offline(link) if self.offline_default.is_some() => link.sample_rate,
            _ => return,
        };
        let just_stopped = self
            .idle_since
            .is_some_and(|since| since.elapsed() < FADE_WAIT_MAX);
        if !self.shared.is_playing() && !just_stopped {
            return;
        }
        let held = f64::from(self.shared.latency_frames()) / f64::from(rate.max(1));
        self.set_playing(false);
        // The callback fades when it next runs; the one after it writes silence.
        let (seen, started) = (self.shared.callbacks(), Instant::now());
        while self.shared.callbacks().wrapping_sub(seen) < 2 && started.elapsed() < FADE_WAIT_MAX {
            std::thread::sleep(Duration::from_millis(2));
        }
        let tail = FADE_OUT.as_secs_f64() + held;
        std::thread::sleep(Duration::from_secs_f64(
            tail.clamp(0.0, TAIL_MAX.as_secs_f64()),
        ));
    }

    /// Closes the output and lets go of the device: exclusive access is given back and
    /// a changed sample rate or format is put back the way it was. What sounds is
    /// faded out first.
    pub fn close_output(&mut self) {
        self.fade_out_before_closing();
        self.drop_output();
    }

    /// [`Engine::close_output`] without the fade: for a device that is gone or does
    /// not ask for audio any more, or a stream the system has stopped already.
    pub fn drop_output(&mut self) {
        if let Some(closes) = &self.offline_closes {
            closes.fetch_add(1, Ordering::Relaxed);
        }
        // The stream goes first; the device is only reconfigured once nothing plays.
        self.close_stream();
        self.hold = None;
        self.hardware_bits = None;
    }

    /// Starts a new feed at `start_ms` of `first`. Audio of the previous feed keeps playing
    /// until the new one has pre-buffered, then the callback cross-switches with a short fade.
    pub fn start_feed(
        &mut self,
        first: TrackRequest,
        start_ms: u64,
        next: Arc<NextSlot>,
    ) -> Result<u16, OutputError> {
        let Some(out_rate) = self.sample_rate() else {
            return Err(OutputError::NoDevice);
        };
        self.last_epoch = if self.last_epoch == u16::MAX {
            1
        } else {
            self.last_epoch + 1
        };
        let epoch = self.last_epoch;
        // (The numbers go round: one that drained 65535 feeds ago is not this one.
        // Only then is it forgotten: the feed that plays on until this one is ready
        // may have drained a moment ago, and the player is told of that.)
        if self.shared.drained_epoch() == epoch {
            self.shared.forget_drained();
        }
        if self.reported_drain == epoch {
            self.reported_drain = 0;
        }
        let params = FeedParams {
            epoch,
            out_rate,
            first,
            start_ms,
            next,
            rg: self.rg.clone(),
            events: self.feed_tx.clone(),
            memory: self.settings.memory_playback,
            limited: self.limited.clone(),
            eq: self.eq.clone(),
            crossfeed: self.crossfeed.clone(),
            peq: self.peq.clone(),
            speed: self.speed,
            filter: self.settings.filter,
            room: self.room.clone(),
            spatial: self.spatial,
            kept: self.kept.clone(),
        };
        // The file that is kept in memory is this feed's from here on: a feed before
        // it that is still opening a file does not put that one in its place.
        self.kept.hand_to(epoch);
        let handle = FeedHandle::spawn(params)
            .ok_or_else(|| OutputError::Backend("cannot spawn decode thread".into()))?;
        self.drained_at = None;
        self.loading = Some(handle); // replaces (and cancels) a feed that was still loading
        // Silence whatever is playing right now; only the new feed may be heard. The old
        // feed is abandoned: its decode thread stops and its remaining events are stale.
        self.shared.require_epoch(epoch);
        self.active = None;
        Ok(epoch)
    }

    /// Drops all feeds. The callback keeps the last consumer until it is replaced, but
    /// with `playing` false it stays silent.
    pub fn stop_feeds(&mut self) {
        self.loading = None;
        self.active = None;
        // (Nothing plays: the file that was kept in memory for it is let go of, and
        // a decode thread that has not noticed yet keeps none.)
        self.kept.close();
    }

    pub fn active_epoch(&self) -> Option<u16> {
        self.active.as_ref().map(|f| f.epoch)
    }

    pub fn loading_epoch(&self) -> Option<u16> {
        self.loading.as_ref().map(|f| f.epoch)
    }

    pub fn set_playing(&mut self, playing: bool) {
        self.shared.set_playing(playing);
        if playing {
            self.wake_stream();
        } else {
            self.idle_since = Some(Instant::now());
        }
    }

    /// Something else has taken the sound (a call, another app's music: an
    /// interruption on a phone). The system stops the stream itself then, and the
    /// library the stream is of marks it so: on an iPhone it is started again only
    /// when the system says that playing may go on, which it does not always say.
    /// What is known of the stream here would stay "running", and the next start
    /// would start nothing: no sound, until the stall was noticed.
    ///
    /// So the stream is stopped here as well (after the fade the callback makes when
    /// it still runs), and whoever plays next starts it in earnest. A stream that
    /// is stopped already stays as it is.
    pub fn stop_for_interruption(&mut self) {
        self.fade_out_before_closing();
        if let Sink::Device(stream) = &mut self.sink
            && let Err(e) = stream.set_running(false)
        {
            tracing::debug!("could not stop the output stream: {e}");
        }
    }

    fn wake_stream(&mut self) {
        self.idle_since = if self.shared.is_playing() {
            None
        } else {
            Some(Instant::now())
        };
        if let Sink::Device(stream) = &mut self.sink {
            let had_run = stream.has_run();
            if let Err(e) = stream.set_running(true) {
                tracing::warn!("could not start output stream: {e}");
                self.start_failed = Some(had_run);
            }
        }
    }

    /// Tells the output whether the samples being decoded are still the file's own
    /// (see `RenderShared::set_processed`).
    pub fn set_processed(&self, processed: bool) {
        self.shared.set_processed(processed);
    }

    /// Width of the integer format dither is being added for, while it is.
    pub fn dither_bits(&self) -> Option<u32> {
        match self.hardware_bits {
            Some((bits, false)) if self.shared.dither_active() => Some(bits),
            _ => None,
        }
    }

    /// `volume` is the 0..=1 slider value.
    pub fn set_volume(&self, volume: f32) {
        self.shared.set_volume_gain(volume_to_gain(volume));
    }

    pub fn set_replaygain(&self, settings: ReplayGainSettings) {
        self.rg.set(settings);
    }

    /// Sets the equalizer. What is playing glides to it; it is heard once the audio
    /// already decoded (up to a second) has been played.
    pub fn set_eq(&self, settings: EqSettings) {
        self.eq.set(settings);
    }

    pub fn eq(&self) -> EqSettings {
        self.eq.get()
    }

    /// Sets the parametric correction profile (`None`: none). Like the equalizer it is
    /// cross-faded to and heard once the audio already decoded has been played.
    pub fn set_correction(&self, profile: Option<PeqProfile>) {
        self.peq.set(profile);
    }

    /// Sets the headphone crossfeed. Like the equalizer it is cross-faded to and heard
    /// once the audio already decoded has been played.
    pub fn set_crossfeed(&self, setting: Crossfeed) {
        self.crossfeed.store(setting.to_u8(), Ordering::Relaxed);
    }

    /// Sets how fast songs go, as a multiple of their own speed. It holds for the
    /// feeds started after this: the one that is playing goes on as it was started.
    pub fn set_speed(&mut self, speed: f32) {
        self.speed = speed;
    }

    /// Sets the room correction (or none). Like the speed it holds for the feeds
    /// started after this.
    pub fn set_room(&mut self, room: Option<Arc<super::room::Impulse>>) {
        self.room = room;
    }

    /// Sets whether files are played through virtual speakers. Like the room
    /// correction it holds for the feeds started after this.
    pub fn set_spatial(&mut self, on: bool) {
        self.spatial = on;
    }

    /// `(epoch, frames)` played by the callback, compensated for output latency.
    pub fn played(&self) -> (u16, u64) {
        let (epoch, frames) = self.shared.position();
        (
            epoch,
            frames.saturating_sub(u64::from(self.shared.latency_frames())),
        )
    }

    /// Frames of the active feed that are decoded but not yet played, and whether its
    /// decode thread has finished. `None` while no feed is active in the renderer.
    pub fn active_buffered(&self) -> Option<(u64, bool)> {
        let feed = self.active.as_ref()?;
        let (epoch, consumed) = self.shared.position();
        let consumed = if epoch == feed.epoch { consumed } else { 0 };
        Some((
            feed.written_frames().saturating_sub(consumed),
            feed.is_finished(),
        ))
    }

    /// True when feed `epoch` has audio that the device would be given if it asked for
    /// it (or is complete). If nothing is heard in that situation, the output side is
    /// at fault, not the file.
    ///
    /// Not all that is decoded is such audio. A new feed is handed to the output only
    /// when it has its prebuffer, and a ring that ran dry is played on only when it
    /// holds its refill: a decode thread that gave a little and then hung (a drive
    /// that died, a server that stopped sending) leaves less than that. It is the
    /// engine that holds those frames back, and the file that failed.
    pub fn feed_has_audio(&self, epoch: u16) -> bool {
        let rate = self.sample_rate().unwrap_or(48_000);
        if let Some(feed) = self.active.as_ref().filter(|f| f.epoch == epoch) {
            let (played_epoch, consumed) = self.shared.position();
            let consumed = if played_epoch == epoch { consumed } else { 0 };
            let waiting = feed.written_frames().saturating_sub(consumed);
            return feed.is_finished() || waiting >= refill_frames(rate).max(1) as u64;
        }
        self.loading
            .as_ref()
            .is_some_and(|f| f.epoch == epoch && prebuffered(f, rate))
    }

    pub fn underruns(&self) -> u64 {
        self.shared.underruns()
    }

    /// Frames decoded so far whose gain the peak limiter turned down because they
    /// would have exceeded full scale (see `limiter.rs`). Counted where the audio is
    /// decoded, up to a second before it is heard.
    pub fn limited_frames(&self) -> u64 {
        self.limited.load(Ordering::Relaxed)
    }

    /// Housekeeping; call every ~20 ms. Appends events for the controller.
    pub fn poll(&mut self, events: &mut Vec<EngineEvent>) {
        // Free feeds the callback has finished with (deallocation happens here, not in the callback).
        if let Some(link) = self.link_mut() {
            while link.garbage.pop().is_ok() {}
        }

        // Promote the loading feed once it has enough audio (or is already complete).
        let rate = self.sample_rate().unwrap_or(48_000);
        let ready = self.loading.as_ref().is_some_and(|f| prebuffered(f, rate));
        if ready && let Some(mut feed) = self.loading.take() {
            let mut handed_over = false;
            if let Some(consumer) = feed.take_consumer() {
                match self.link_mut().map(|link| link.incoming.push(consumer)) {
                    Some(Ok(())) => handed_over = true,
                    Some(Err(rtrb::PushError::Full(consumer))) => feed.put_back_consumer(consumer),
                    None => {}
                }
            }
            if handed_over {
                self.active = Some(feed);
                self.wake_stream();
            } else {
                self.loading = Some(feed); // retry on the next poll
            }
        }

        while let Ok(event) = self.feed_rx.try_recv() {
            let current = |epoch: u16| {
                self.active.as_ref().is_some_and(|f| f.epoch == epoch)
                    || self.loading.as_ref().is_some_and(|f| f.epoch == epoch)
            };
            // Events of abandoned feeds are stale by definition.
            match event {
                FeedEvent::TrackStarted {
                    epoch,
                    item_id,
                    track_id,
                    at_frame,
                    start_ms,
                    info,
                    limited_before,
                } if current(epoch) => {
                    events.push(EngineEvent::TrackStarted {
                        epoch,
                        item_id,
                        track_id,
                        at_frame,
                        start_ms,
                        info,
                        limited_before,
                    });
                }
                FeedEvent::TrackFailed {
                    epoch,
                    item_id,
                    track_id,
                    error,
                } if current(epoch) => {
                    events.push(EngineEvent::TrackFailed {
                        epoch,
                        item_id,
                        track_id,
                        error,
                    });
                }
                FeedEvent::Finished {
                    epoch,
                    total_frames,
                } if current(epoch) => {
                    events.push(EngineEvent::FeedFinished {
                        epoch,
                        total_frames,
                    });
                }
                _ => {}
            }
        }

        let drained = self.shared.drained_epoch();
        if drained != 0 && drained != self.reported_drain && self.active_epoch() == Some(drained) {
            self.reported_drain = drained;
            self.drained_at = Some(Instant::now());
            events.push(EngineEvent::Drained { epoch: drained });
        }

        let signal = self.signals.take();
        if signal.other_errors > 0 {
            tracing::debug!(count = signal.other_errors, "output backend errors");
        }
        // Only a real device can tell us whether it is still there; offline sinks trust the signal.
        let device_id = match &self.sink {
            Sink::Device(stream) => Some(stream.device_id.clone()),
            Sink::Offline(_) if self.offline_default.is_some() => Some(String::new()),
            _ => None,
        };
        let start_failed = self.start_failed.take();
        let ends_alone = match &self.sink {
            Sink::Device(_) => output::ENDS_STREAMS_OF_PRESENT_DEVICES,
            _ => self.offline_listed.is_some(),
        };
        // (A stream that was only just opened and does not start is an output that
        // does not work, as in `loss_of`.)
        let first_told =
            ends_alone && self.lost_at.is_none() && (signal.lost || start_failed == Some(true));
        if first_told {
            self.lost_at = Some(Instant::now());
        }
        if let Some(since) = self.lost_at.map(|at| at.elapsed()) {
            // The stream is dead whatever became of its device, and nothing else that is
            // reported of it matters. The list is asked at once and once more after the
            // moment, not with every poll in between.
            if first_told || since >= LOSS_RECHECK {
                match loss_in_doubt(self.still_listed(), self.default_moved(), since) {
                    None => tracing::debug!("a stream was lost and its device is still listed"),
                    // One such end after the other: an output that does not work.
                    Some(Loss::Stale) if !self.reroutes.another(Instant::now()) => {
                        tracing::warn!("the output ends every stream that is started on it");
                        self.answer_loss(Loss::Device, events);
                    }
                    Some(loss) => self.answer_loss(loss, events),
                }
            }
        } else if signal.lost || start_failed.is_some() {
            let (reroutes, present) = match &self.sink {
                Sink::Device(_) => (
                    output::SYSTEM_REROUTES,
                    device_id.as_deref().and_then(output::device_present),
                ),
                _ => (self.offline_routed.is_some(), self.offline_routed),
            };
            // (Reported lost as well: then that is what happened to the stream, and
            // that it would not start only follows from it.)
            let start_failed = start_failed.filter(|_| !signal.lost);
            let loss = match loss_of(reroutes, present, start_failed) {
                // One change of the route after the other, without an end: an
                // output that does not work (see `RerouteRow`).
                Loss::Rerouted if !self.reroutes.another(Instant::now()) => {
                    tracing::warn!("the output ends every stream that is started on it");
                    Loss::Device
                }
                loss => loss,
            };
            self.answer_loss(loss, events);
        } else if signal.invalidated {
            // A stream is also invalidated when its device is unplugged. Reopening would
            // then land on the default device, i.e. move the music to the speakers.
            let gone = device_id
                .as_deref()
                .is_some_and(|id| output::device_present(id) == Some(false));
            // While we set the device's rate ourselves, the notification of our own
            // change can arrive after the stream was opened at the new rate. A stream
            // whose device runs at the stream's rate has nothing to be rebuilt for, and
            // rebuilding would change the rate again: a loop.
            let stale = !gone
                && self.hold.is_some()
                && device_id.as_deref().and_then(output::device_nominal_rate) == self.sample_rate();
            if stale {
                tracing::debug!("rate notification for the rate already in use; ignored");
                // The stream itself is fine, but the backend stopped it before telling
                // us. Without this the music would stay silent until the stall watchdog.
                if let Sink::Device(stream) = &mut self.sink
                    && let Err(e) = stream.resume_after_notification()
                {
                    tracing::warn!("could not restart the output stream: {e}");
                    self.signals.signal_lost();
                }
            } else {
                tracing::info!(gone, "output stream invalidated");
                if gone {
                    self.drop_output();
                    events.push(EngineEvent::DeviceLost);
                } else {
                    // Keep the claim: the player reopens the stream on the same device.
                    self.close_stream();
                    events.push(EngineEvent::OutputChanged);
                }
            }
        } else if self.last_device_poll.elapsed() >= DEVICE_POLL
            && let Some(current_id) = device_id
        {
            // Follow the system default device, but only when the user changed it while the
            // old device is still connected. A vanished device is "lost", never silently
            // replaced. One failed lookup proves nothing (the device list is briefly
            // incomplete while the system reconfigures), so it takes two in a row.
            self.last_device_poll = Instant::now();
            let present = match &self.offline_default {
                Some(_) => Some(true),
                None => output::device_present(&current_id),
            };
            let default_id = || {
                self.offline_default
                    .clone()
                    .or_else(output::default_output_id)
            };
            match present {
                Some(false) => {
                    self.device_missing_polls += 1;
                    if self.device_missing_polls >= DEVICE_MISSING_POLLS {
                        tracing::warn!("output device no longer listed");
                        self.drop_output();
                        events.push(EngineEvent::DeviceLost);
                    }
                }
                Some(true) => {
                    self.device_missing_polls = 0;
                    // With exclusive access the system moves its default away from the
                    // device we took; that is our doing, not the user choosing a device.
                    let exclusive = self.hold.as_ref().is_some_and(DeviceHold::is_exclusive);
                    if self.device_pref.is_none()
                        && !exclusive
                        && default_id().is_some_and(|id| id != current_id)
                    {
                        self.close_output();
                        events.push(EngineEvent::OutputChanged);
                    }
                }
                // The system could not be asked; keep playing and ask again.
                None => {}
            }
        }

        // Stop the device callback after a while of silence.
        if let (Some(since), Sink::Device(stream)) = (self.idle_since, &mut self.sink)
            && stream.is_running()
            && since.elapsed() >= IDLE_STOP
            && self.loading.is_none()
        {
            let _ = stream.set_running(false);
        }
    }

    /// Closes the stream that was lost and tells what is to become of what plays.
    fn answer_loss(&mut self, loss: Loss, events: &mut Vec<EngineEvent>) {
        match loss {
            Loss::Device => {
                tracing::warn!("output device lost");
                self.drop_output();
                events.push(EngineEvent::DeviceLost);
            }
            Loss::Rerouted => {
                tracing::info!("the system moved the sound to another output");
                self.close_stream();
                events.push(EngineEvent::OutputRerouted);
            }
            Loss::Stale => {
                tracing::info!("the output stream ended and its device did not; opening anew");
                self.close_stream();
                events.push(EngineEvent::OutputChanged);
            }
        }
    }

    /// Whether the device of the open stream is among the connected ones (`None`: the
    /// system could not be asked).
    fn still_listed(&self) -> Option<bool> {
        match &self.sink {
            Sink::Device(stream) => output::device_present(&stream.device_id),
            _ => self.offline_listed,
        }
    }

    /// Whether the open stream follows the system's default device and that is another
    /// one by now.
    fn default_moved(&self) -> bool {
        match &self.sink {
            Sink::Device(stream) => {
                self.device_pref.is_none()
                    && output::default_output_id().is_some_and(|id| id != stream.device_id)
            }
            _ => self
                .offline_default
                .as_ref()
                .is_some_and(|id| !id.is_empty()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::render::FeedConsumer;
    use std::sync::atomic::AtomicBool;

    /// What the stall watchdog asks when nothing is heard: only audio that would be
    /// played counts as waiting for the device. A feed that has less than it is given
    /// before it is first played, or less than a ring that ran dry is played on
    /// with, is held back by the engine itself: there the file is what gives nothing.
    #[test]
    fn only_audio_that_would_be_played_waits_for_the_device() {
        let (mut engine, mut renderer) =
            Engine::new_offline(48_000, 1.0, ReplayGainSettings::default());
        // 0.12 s at 48 kHz, for the prebuffer and for the refill.
        let enough = 5_760;
        // A feed that is loading.
        engine.loading = Some(FeedHandle::stand_in(3, 0, false));
        assert!(!engine.feed_has_audio(3));
        engine.loading = Some(FeedHandle::stand_in(3, enough - 1, false));
        assert!(!engine.feed_has_audio(3), "less than its prebuffer");
        engine.loading = Some(FeedHandle::stand_in(3, enough, false));
        assert!(engine.feed_has_audio(3));
        engine.loading = Some(FeedHandle::stand_in(3, 10, true));
        assert!(engine.feed_has_audio(3), "all there will be");
        assert!(!engine.feed_has_audio(4), "another feed");
        // The feed that plays: the renderer has taken the 1,000 frames it found.
        engine.loading = None;
        let (mut tx, rx) = rtrb::RingBuffer::new(96_000);
        for _ in 0..2_000 {
            tx.push(0.1f32).expect("room");
        }
        let consumer = FeedConsumer {
            epoch: 3,
            consumer: rx,
            finished: Arc::new(AtomicBool::new(false)),
            from_start: true,
        };
        let link = engine.link_mut().expect("an offline output");
        assert!(link.incoming.push(consumer).is_ok());
        engine.shared.set_playing(true);
        let mut out = vec![0f32; 4_096];
        renderer.render(&mut out, 2);
        assert_eq!(engine.shared.position(), (3, 1_000));
        engine.active = Some(FeedHandle::stand_in(3, 1_000, false));
        assert!(!engine.feed_has_audio(3), "nothing more was decoded");
        engine.active = Some(FeedHandle::stand_in(3, 1_000 + enough - 1, false));
        assert!(!engine.feed_has_audio(3), "less than the refill");
        engine.active = Some(FeedHandle::stand_in(3, 1_000 + enough, false));
        assert!(engine.feed_has_audio(3));
        engine.active = Some(FeedHandle::stand_in(3, 1_000, true));
        assert!(
            engine.feed_has_audio(3),
            "complete: its end is the device's to play"
        );
    }

    /// A stream that is reported lost has lost its device where the app opens a
    /// device of its own (macOS, Windows): also a chosen device that the list still
    /// names. Where the system routes the sound by itself (Android) and the output is
    /// still there, the stream was ended for a change of the route: a new one is
    /// opened, after a moment when the old one was sounding, at once when it had
    /// only gone stale while idle. A stream that was just opened and does not start
    /// is an output that does not work, there too.
    #[test]
    fn a_lost_stream_is_a_lost_device_only_where_the_app_chose_the_device() {
        let starts = [None, Some(true), Some(false)];
        for present in [None, Some(false), Some(true)] {
            for start_failed in starts {
                assert_eq!(loss_of(false, present, start_failed), Loss::Device);
            }
        }
        assert_eq!(loss_of(true, Some(true), None), Loss::Rerouted);
        assert_eq!(loss_of(true, Some(true), Some(true)), Loss::Stale);
        assert_eq!(loss_of(true, Some(true), Some(false)), Loss::Device);
        // The output itself is gone (a chosen device that was unplugged), or the
        // system could not be asked: lost.
        for start_failed in starts {
            assert_eq!(loss_of(true, Some(false), start_failed), Loss::Device);
            assert_eq!(loss_of(true, None, start_failed), Loss::Device);
        }
    }

    /// The listener chooses another default output in the system while music plays:
    /// what still sounds through the old one, which is there and running, is faded out
    /// before its stream is closed, as when a device is chosen in the app. (It was
    /// once cut off where the music stood: a click.)
    #[test]
    fn another_default_output_ends_the_old_stream_with_a_fade() {
        let (mut engine, mut renderer) =
            Engine::new_offline(48_000, 1.0, ReplayGainSettings::default());
        // Ten seconds of a level that a cut would leave standing.
        let (mut tx, rx) = rtrb::RingBuffer::new(960_000);
        for _ in 0..960_000 {
            tx.push(0.5f32).expect("room");
        }
        let consumer = FeedConsumer {
            epoch: 1,
            consumer: rx,
            finished: Arc::new(AtomicBool::new(false)),
            from_start: true,
        };
        let link = engine.link_mut().expect("an offline output");
        assert!(link.incoming.push(consumer).is_ok());
        engine.active = Some(FeedHandle::stand_in(1, 480_000, false));
        engine.shared.set_playing(true);
        // The device: it asks for a block every few milliseconds.
        let stop = Arc::new(AtomicBool::new(false));
        let last = Arc::new(Mutex::new(0f32));
        let (stopped, heard) = (stop.clone(), last.clone());
        let device = std::thread::spawn(move || {
            let mut out = vec![0f32; 512];
            while !stopped.load(Ordering::Relaxed) {
                renderer.render(&mut out, 2);
                *heard.lock().expect("lock") = out[511];
                std::thread::sleep(Duration::from_millis(4));
            }
        });
        let level = || *last.lock().expect("lock");
        let deadline = Instant::now() + Duration::from_secs(10);
        while level() != 0.5 {
            assert!(Instant::now() < deadline, "the music never sounded");
            std::thread::sleep(Duration::from_millis(1));
        }
        engine.offline_default = Some("another device".to_string());
        let mut events = Vec::new();
        while events.is_empty() {
            assert!(Instant::now() < deadline, "the change was not seen");
            engine.poll(&mut events);
            std::thread::sleep(Duration::from_millis(1));
        }
        let at_the_close = level();
        stop.store(true, Ordering::Relaxed);
        device.join().expect("the device's thread");
        assert_eq!(events, vec![EngineEvent::OutputChanged]);
        assert_eq!(at_the_close, 0.0, "faded out, not cut off");
    }

    /// What the engine tells the player when the stream's error callback reports the
    /// device as gone, with the presence check stood in for: the route was changed
    /// (the output is there), or the device is lost. Either way the stream's feeds
    /// are stopped.
    #[test]
    fn a_stream_ended_by_a_change_of_route_is_told_apart_from_a_lost_device() {
        for (routed, expected) in [
            (None, EngineEvent::DeviceLost),
            (Some(false), EngineEvent::DeviceLost),
            (Some(true), EngineEvent::OutputRerouted),
        ] {
            let (mut engine, _renderer) =
                Engine::new_offline(48_000, 1.0, ReplayGainSettings::default());
            engine.set_offline_routed(routed);
            engine.active = Some(FeedHandle::stand_in(1, 48_000, false));
            engine.output_signals().signal_lost();
            let mut events = Vec::new();
            engine.poll(&mut events);
            assert_eq!(events, vec![expected], "{routed:?}");
            assert_eq!(engine.active_epoch(), None);
            // Told once.
            events.clear();
            engine.poll(&mut events);
            assert!(events.is_empty(), "{routed:?}: {events:?}");
        }
    }

    /// Windows ends a stream both when its device is unplugged and when the device only
    /// got another format, in the same words. Only a device that is still listed a
    /// moment later, and still the one the sound goes to, was not unplugged.
    #[test]
    fn a_lost_stream_on_windows_is_told_by_what_became_of_its_device() {
        let (now, later) = (Duration::ZERO, LOSS_RECHECK);
        assert_eq!(loss_in_doubt(Some(true), false, now), None, "asked again");
        assert_eq!(loss_in_doubt(Some(true), false, later), Some(Loss::Stale));
        for since in [now, later] {
            for moved in [false, true] {
                // Gone, or the system could not be asked.
                assert_eq!(loss_in_doubt(Some(false), moved, since), Some(Loss::Device));
                assert_eq!(loss_in_doubt(None, moved, since), Some(Loss::Device));
            }
            // The list lags behind the plug, the system's choice does not: the music
            // must not go on through the speakers.
            assert_eq!(loss_in_doubt(Some(true), true, since), Some(Loss::Device));
        }
    }

    /// What the engine makes of it: nothing is told while it is in doubt, then the
    /// stream is to be opened anew; a device that vanishes from the list meanwhile, or
    /// is no longer the default, is lost. (The system's new default was once followed
    /// by the poll of the devices, and must not be here.)
    #[test]
    fn a_stream_that_ended_on_a_listed_device_is_opened_anew_after_a_moment() {
        let lost_engine = || {
            let (mut engine, _renderer) =
                Engine::new_offline(48_000, 1.0, ReplayGainSettings::default());
            engine.set_offline_listed(Some(true));
            engine.active = Some(FeedHandle::stand_in(1, 48_000, false));
            engine.output_signals().signal_lost();
            let mut events = Vec::new();
            engine.poll(&mut events);
            assert_eq!(events, Vec::new(), "not known yet");
            engine
        };
        let told = |engine: &mut Engine| {
            let mut events = Vec::new();
            engine.lost_at = Some(Instant::now() - LOSS_RECHECK);
            // (The poll of the devices is due as well.)
            engine.last_device_poll = Instant::now() - DEVICE_POLL;
            engine.poll(&mut events);
            events
        };
        let mut engine = lost_engine();
        assert_eq!(told(&mut engine), vec![EngineEvent::OutputChanged]);
        assert_eq!(engine.active_epoch(), None);
        let mut engine = lost_engine();
        engine.set_offline_listed(Some(false));
        assert_eq!(told(&mut engine), vec![EngineEvent::DeviceLost]);
        let mut engine = lost_engine();
        engine.offline_default = Some("the speakers".to_string());
        assert_eq!(told(&mut engine), vec![EngineEvent::DeviceLost]);
        // Not listed when it is lost: told at once.
        let (mut engine, _renderer) =
            Engine::new_offline(48_000, 1.0, ReplayGainSettings::default());
        engine.set_offline_listed(Some(false));
        engine.output_signals().signal_lost();
        let mut events = Vec::new();
        engine.poll(&mut events);
        assert_eq!(events, vec![EngineEvent::DeviceLost]);
        // A stream closed for another reason meanwhile leaves nothing in doubt.
        let mut engine = lost_engine();
        engine.close_output();
        assert_eq!(engine.lost_at, None);
        // A device that ends every stream does not work.
        let (mut engine, _renderer) =
            Engine::new_offline(48_000, 1.0, ReplayGainSettings::default());
        engine.set_offline_listed(Some(true));
        let mut events = Vec::new();
        for _ in 0..=MAX_REROUTES_IN_A_ROW {
            engine.output_signals().signal_lost();
            engine.poll(&mut events);
            events.extend(told(&mut engine));
        }
        assert_eq!(events.pop(), Some(EngineEvent::DeviceLost));
        assert_eq!(events.len(), MAX_REROUTES_IN_A_ROW as usize);
        assert!(events.iter().all(|e| *e == EngineEvent::OutputChanged));
    }

    /// An output that ends every stream right after it was started (and is "still
    /// there" each time) is not a change of the route, whatever the system says: a
    /// song would be started on it again and again, without a sound and without a
    /// word. After a few such ends in a row the device counts as lost, and the
    /// listener is told.
    #[test]
    fn streams_that_end_one_right_after_the_other_are_a_lost_device() {
        let (mut engine, _renderer) =
            Engine::new_offline(48_000, 1.0, ReplayGainSettings::default());
        engine.set_offline_routed(Some(true));
        let mut told = Vec::new();
        for _ in 0..20 {
            engine.active = Some(FeedHandle::stand_in(1, 48_000, false));
            engine.output_signals().signal_lost();
            engine.poll(&mut told);
        }
        // As many as are believed, then lost; and counted anew from there.
        let row = MAX_REROUTES_IN_A_ROW as usize;
        for (at, event) in told.iter().enumerate() {
            let expected = if (at + 1) % (row + 1) == 0 {
                EngineEvent::DeviceLost
            } else {
                EngineEvent::OutputRerouted
            };
            assert_eq!(*event, expected, "the {at}th of {told:?}");
        }
        assert_eq!(told.len(), 20);
    }

    /// Changes of the route are "in a row" while each comes soon after the one
    /// before. One that comes after a quiet while begins a row of its own: a
    /// listener may connect and take off headphones all day.
    #[test]
    fn changes_of_the_route_are_counted_only_while_they_follow_closely() {
        let start = Instant::now();
        let soon = REROUTE_ROW / 4;
        let mut row = RerouteRow::default();
        let mut now = start;
        for _ in 0..MAX_REROUTES_IN_A_ROW {
            assert!(row.another(now));
            now += soon;
        }
        assert!(!row.another(now), "one too many");
        // After a quiet while every one is the first again, however many there are.
        let mut row = RerouteRow::default();
        let mut now = start;
        for _ in 0..3 * MAX_REROUTES_IN_A_ROW {
            assert!(row.another(now));
            now += REROUTE_ROW;
        }
        // Closely, then a pause, then closely again: neither row is too long.
        let mut row = RerouteRow::default();
        let mut now = start;
        for _ in 0..2 {
            for _ in 0..MAX_REROUTES_IN_A_ROW {
                assert!(row.another(now));
                now += soon;
            }
            now += REROUTE_ROW;
        }
    }
}
