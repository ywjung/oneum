//! What the tests of the player thread share (included with `mod player_support;`): a
//! library that answers from memory ([`TestHost`]), and a player with an offline engine
//! and a thread that stands in for the audio device ([`Rig`]).
#![allow(dead_code)]

use oneum::audio::decoder::TrackDecoder;
use oneum::audio::output::OutputSignals;
use oneum::audio::render::{RenderShared, Renderer};
use oneum::audio::{Engine, ReplayGainSettings};
use oneum::model::{ReplayGainTags, TrackId};
use oneum::playback::player;
use oneum::playback::{
    Command, PlayableTrack, PlayerConfig, PlayerHandle, PlayerHost, PlayerSnapshot, Session,
};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const A: TrackId = 1; // gap_a.wav (1 s)
pub const B: TrackId = 2; // gap_b.wav (1 s)
pub const MONO: TrackId = 3; // tone_mono.wav (1 s)
pub const FLAC_A: TrackId = 4;
pub const GONE: TrackId = 50; // library believes it exists, file is missing
pub const OFFLINE: TrackId = 51; // library already knows it is unavailable
pub const FADE_GUARD: usize = 400;

pub fn fixture(name: &str) -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures")).join(name)
}

pub fn decode_all(name: &str) -> Vec<f32> {
    let mut dec = TrackDecoder::open(&fixture(name)).expect("fixture opens");
    let (mut all, mut buf) = (Vec::new(), Vec::new());
    while dec.next(&mut buf).expect("fixture decodes") {
        all.extend_from_slice(&buf);
    }
    all
}

#[derive(Default)]
pub struct TestHost {
    pub tracks: HashMap<TrackId, PlayableTrack>,
    pub plays: Mutex<Vec<TrackId>>,
    /// What the player told of how long counted plays were listened to, as it came.
    pub listened: Mutex<Vec<(TrackId, u64)>>,
    pub session: Mutex<Option<Session>>,
    pub saved: Mutex<Option<Session>>,
    pub saves: AtomicUsize,
    /// Saves that had to rewrite the queue's items.
    pub queue_saves: AtomicUsize,
    /// While set, saving the session fails (a full disk, a locked database).
    pub fail_saves: AtomicBool,
    /// Where long tracks were left off.
    pub resume: Mutex<HashMap<TrackId, u64>>,
    pub failed_saves: AtomicUsize,
    /// While set, looking a track up does not return: a stand-in for the player thread
    /// being stuck in a call into a device driver that has hung.
    pub hang: AtomicBool,
    pub changes: AtomicUsize,
    /// What the host's "library" has to offer the radio, in order of preference.
    pub radio_pool: Vec<TrackId>,
    /// Tracks the "library" no longer has, and those of them it took into another.
    pub gone: Mutex<HashMap<TrackId, Option<TrackId>>>,
    /// Tracks the "library" has and knows to be out of reach for now.
    pub away: Mutex<HashSet<TrackId>>,
    /// The stars tracks have (none where nothing is said).
    pub stars: HashMap<TrackId, u8>,
    /// Seeds the radio was asked about.
    pub radio_asked: Mutex<Vec<TrackId>>,
    /// While set, something else has the sound (a call): none may be made.
    pub silenced: AtomicBool,
    /// The player's answers to the ends of interruptions: played on, or not.
    pub settled: Mutex<Vec<bool>>,
    /// Called before a track is looked up: where a test stands in for a library that
    /// takes its time (or for a player thread that is not given any).
    pub on_lookup: Mutex<Option<LookupHook>>,
}

pub type LookupHook = Box<dyn Fn(TrackId) + Send + Sync>;

impl TestHost {
    pub fn new() -> Self {
        let mut tracks = HashMap::new();
        let mut add = |id: TrackId, file: &str, available: bool| {
            tracks.insert(
                id,
                PlayableTrack {
                    path: fixture(file),
                    replaygain: ReplayGainTags::default(),
                    duration_ms: 1000,
                    available,
                    sample_rate: 0,
                    bit_depth: None,
                    album_key: 0,
                },
            );
        };
        add(A, "gap_a.wav", true);
        add(B, "gap_b.wav", true);
        add(MONO, "tone_mono.wav", true);
        add(FLAC_A, "gap_a.flac", true);
        add(GONE, "not_there.flac", true);
        add(OFFLINE, "gap_a.wav", false);
        for id in 100..130 {
            add(id, "missing_many.flac", true);
        }
        Self {
            tracks,
            ..Default::default()
        }
    }
    /// Adds a track outside the fixture set.
    pub fn with_track(mut self, id: TrackId, path: PathBuf, duration_ms: u64) -> Self {
        self.tracks.insert(
            id,
            PlayableTrack {
                path,
                replaygain: ReplayGainTags::default(),
                duration_ms,
                available: true,
                sample_rate: 0,
                bit_depth: None,
                album_key: 0,
            },
        );
        self
    }
    /// Sets what the library knows as the track's sample rate.
    pub fn with_rate(mut self, id: TrackId, sample_rate: u32) -> Self {
        self.tracks.get_mut(&id).expect("track exists").sample_rate = sample_rate;
        self
    }
    /// Sets what the library knows as the track's bit depth.
    pub fn with_bits(mut self, id: TrackId, bits: u8) -> Self {
        self.tracks.get_mut(&id).expect("track exists").bit_depth = Some(bits);
        self
    }
    pub fn plays(&self) -> Vec<TrackId> {
        self.plays.lock().expect("lock").clone()
    }
    pub fn listened(&self) -> Vec<(TrackId, u64)> {
        self.listened.lock().expect("lock").clone()
    }
}

impl PlayerHost for TestHost {
    fn track(&self, id: TrackId) -> Option<PlayableTrack> {
        while self.hang.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(2));
        }
        if let Some(hook) = self.on_lookup.lock().unwrap().as_ref() {
            hook(id);
        }
        if self.gone.lock().unwrap().contains_key(&id) {
            return None;
        }
        let mut track = self.tracks.get(&id).cloned()?;
        track.available &= !self.away.lock().unwrap().contains(&id);
        Some(track)
    }
    fn rating_of(&self, id: TrackId) -> u8 {
        self.stars.get(&id).copied().unwrap_or(0)
    }
    fn merged_into(&self, id: TrackId) -> Option<TrackId> {
        self.gone.lock().unwrap().get(&id).copied().flatten()
    }
    fn record_play(&self, id: TrackId) {
        self.plays.lock().expect("lock").push(id);
    }
    fn record_listened(&self, id: TrackId, listened_ms: u64) {
        self.listened.lock().expect("lock").push((id, listened_ms));
    }
    fn radio_picks(&self, seed: TrackId, exclude: &[TrackId], count: usize) -> Vec<TrackId> {
        self.radio_asked.lock().expect("lock").push(seed);
        self.radio_pool
            .iter()
            .copied()
            .filter(|id| !exclude.contains(id))
            .take(count)
            .collect()
    }
    fn load_session(&self) -> Option<Session> {
        self.session.lock().expect("lock").clone()
    }
    fn resume_point(&self, id: TrackId) -> Option<u64> {
        self.resume.lock().expect("lock").get(&id).copied()
    }
    fn set_resume_point(&self, id: TrackId, position_ms: Option<u64>) {
        let mut resume = self.resume.lock().expect("lock");
        match position_ms {
            Some(ms) => resume.insert(id, ms),
            None => resume.remove(&id),
        };
    }
    fn save_session(&self, session: &Session, queue_changed: bool) -> bool {
        if self.fail_saves.load(Ordering::Relaxed) {
            self.failed_saves.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        *self.saved.lock().expect("lock") = Some(session.clone());
        self.saves.fetch_add(1, Ordering::Relaxed);
        if queue_changed {
            self.queue_saves.fetch_add(1, Ordering::Relaxed);
        }
        true
    }
    fn changed(&self) {
        self.changes.fetch_add(1, Ordering::Relaxed);
    }
    fn may_sound(&self) -> bool {
        !self.silenced.load(Ordering::Relaxed)
    }
    fn interruption_settled(&self, resumed: bool) {
        self.settled.lock().expect("lock").push(resumed);
    }
}

/// Rendered audio grouped by feed epoch, in the order it was heard.
pub type HeardAudio = Arc<Mutex<Vec<(u16, Vec<f32>)>>>;

/// What the "device" was given, block by block: enough to tell whether it was silent
/// while it should have been, without keeping the sound.
#[derive(Default)]
pub struct Blocks {
    /// Blocks rendered so far.
    pub count: AtomicU64,
    /// The number (from 1) of the last block that was not silent.
    pub last_sound: AtomicU64,
    /// Samples that were no numbers, or beyond full scale.
    pub bad: AtomicU64,
}

/// Stands in for the audio device: pulls from the renderer on its own thread, about six
/// times faster than real time, and records what was consumed per feed.
pub struct Rig<H: PlayerHost = TestHost> {
    pub player: PlayerHandle,
    pub host: Arc<H>,
    pub audio: HeardAudio,
    pub stop: Arc<AtomicBool>,
    /// Stands in for the error callback of the device stream.
    pub signals: Arc<OutputSignals>,
    /// Sleep between rendered blocks, in ms. 2 = about six times real time, 12 = real time.
    pub pace_ms: Arc<AtomicU64>,
    /// While set, the "device" does not ask for audio at all.
    pub frozen: Arc<AtomicBool>,
    /// What the renderer shares with the engine: how often the "device" found nothing
    /// to play (see `Rig::ran_dry`).
    pub output: Arc<RenderShared>,
    pub blocks: Arc<Blocks>,
    /// Whether what is heard is kept in `audio` (a long test does without).
    pub keep_audio: Arc<AtomicBool>,
    pub threads: Vec<std::thread::JoinHandle<()>>,
}

impl Rig {
    pub fn start(host: TestHost) -> Self {
        Self::start_with(host, Duration::from_secs(15))
    }

    pub fn start_with(host: TestHost, stall_timeout: Duration) -> Self {
        Self::start_configured(host, stall_timeout, |_| {})
    }

    /// `configure` sets the offline engine up before the player takes it.
    pub fn start_configured(
        host: TestHost,
        stall_timeout: Duration,
        configure: impl FnOnce(&mut Engine) + Send + 'static,
    ) -> Self {
        let config = PlayerConfig {
            default_volume: 1.0,
            stall_timeout,
            ..Default::default()
        };
        Self::start_from(host, config, configure)
    }

    /// A rig whose player is set up as `config` says.
    pub fn start_from(
        host: TestHost,
        config: PlayerConfig,
        configure: impl FnOnce(&mut Engine) + Send + 'static,
    ) -> Self {
        Self::on(Arc::new(host), config, configure)
    }

    /// Waits for something that is not part of the snapshot (play counts, saves).
    pub fn wait_host(&self, what: &str, cond: impl Fn(&TestHost) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(40);
        while !cond(&self.host) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    pub fn track(snap: &PlayerSnapshot) -> Option<TrackId> {
        snap.current.map(|c| c.track_id)
    }
}

impl<H: PlayerHost> Rig<H> {
    /// A rig whose player asks and tells the given host.
    pub fn on(
        host: Arc<H>,
        config: PlayerConfig,
        configure: impl FnOnce(&mut Engine) + Send + 'static,
    ) -> Self {
        let (renderer_tx, renderer_rx) =
            std::sync::mpsc::channel::<(Renderer, Arc<OutputSignals>)>();
        let (player, player_thread) =
            player::spawn_with_engine(host.clone(), config, move |volume| {
                let (mut engine, renderer) =
                    Engine::new_offline(44_100, volume, ReplayGainSettings::default());
                configure(&mut engine);
                renderer_tx
                    .send((renderer, engine.output_signals()))
                    .expect("test is alive");
                engine
            });
        let (mut renderer, signals) = renderer_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("engine created");
        let output = renderer.shared().clone();
        let pace_ms = Arc::new(AtomicU64::new(2));
        let frozen = Arc::new(AtomicBool::new(false));
        let (pace2, frozen2) = (pace_ms.clone(), frozen.clone());
        let audio: HeardAudio = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (audio2, stop2) = (audio.clone(), stop.clone());
        let blocks = Arc::new(Blocks::default());
        let keep_audio = Arc::new(AtomicBool::new(true));
        let (blocks2, keep2) = (blocks.clone(), keep_audio.clone());
        let pump = std::thread::spawn(move || {
            const BLOCK: usize = 512;
            let mut out = vec![0f32; BLOCK * 2];
            // When the next block is due. The pace is kept by the clock and not by the
            // length of each sleep: a machine whose sleeps run long (a CI runner's took
            // several times what was asked) would play far slower than the test means,
            // and time out waiting for a song to end.
            let mut due = Instant::now();
            while !stop2.load(Ordering::Relaxed) {
                if frozen2.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(2));
                    due = Instant::now();
                    continue;
                }
                let (epoch_before, before) = renderer.shared().position();
                renderer.render(&mut out, 2);
                let (epoch_after, after) = renderer.shared().position();
                let bad = out.iter().filter(|s| s.is_nan() || s.abs() > 1.0).count();
                blocks2.bad.fetch_add(bad as u64, Ordering::Relaxed);
                let number = blocks2.count.load(Ordering::Relaxed) + 1;
                if out.iter().any(|s| *s != 0.0) {
                    blocks2.last_sound.store(number, Ordering::Relaxed);
                }
                blocks2.count.store(number, Ordering::Release);
                let (consumed, tail) = if epoch_after == epoch_before {
                    ((after.saturating_sub(before) as usize).min(BLOCK), false)
                } else {
                    ((after as usize).min(BLOCK), true)
                };
                if consumed > 0 && keep2.load(Ordering::Relaxed) {
                    let data = if tail {
                        &out[(BLOCK - consumed) * 2..]
                    } else {
                        &out[..consumed * 2]
                    };
                    let mut audio = audio2.lock().expect("lock");
                    match audio.last_mut() {
                        Some((epoch, pcm)) if *epoch == epoch_after => pcm.extend_from_slice(data),
                        _ => audio.push((epoch_after, data.to_vec())),
                    }
                }
                let pace = Duration::from_millis(pace2.load(Ordering::Relaxed));
                due += pace;
                let now = Instant::now();
                if due > now {
                    std::thread::sleep(due - now);
                } else if now - due > pace * 2 {
                    // Behind by more than two blocks: only two are made up for. A
                    // long sleep must not be followed by a burst that plays a short
                    // song to its end before the test has looked once.
                    due = now - pace * 2;
                }
            }
        });
        Self {
            player,
            host,
            audio,
            stop,
            signals,
            pace_ms,
            frozen,
            output,
            blocks,
            keep_audio,
            threads: vec![player_thread, pump],
        }
    }

    pub fn send(&self, command: Command) {
        self.player.send(command);
    }

    pub fn wait(&self, what: &str, cond: impl Fn(&PlayerSnapshot) -> bool) -> PlayerSnapshot {
        // (Long enough for a twelve-second song on a machine where the rig plays no
        // faster than a clock; what is waited for comes in a moment elsewhere.)
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let snap = self.player.snapshot();
            if cond(&snap) {
                return snap;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; last snapshot: {snap:?}"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// How many frames the output has taken once it has come to rest after the player
    /// stopped it. What was under way at that moment is still taken, however late the
    /// pump thread gets to it on a busy machine: the block that was being rendered (512
    /// frames) and the fade-out that follows it (a few milliseconds). A first reading
    /// taken right away may have neither, and what follows it then looks like sound
    /// that plays on (seen once, 2026-11-17, with every core busy). More than a block
    /// and a fade-out would be just that, and fails here.
    pub fn frames_at_rest(&self) -> usize {
        const UNDER_WAY: usize = 512 + 600;
        let first = self.total_frames();
        let deadline = Instant::now() + Duration::from_secs(10);
        let (mut frames, mut still) = (first, 0);
        while still < 3 {
            std::thread::sleep(Duration::from_millis(10));
            let now = self.total_frames();
            if now == frames {
                still += 1;
            } else {
                (frames, still) = (now, 0);
            }
            assert!(
                Instant::now() < deadline,
                "the output does not come to rest"
            );
        }
        assert!(
            frames <= first + UNDER_WAY,
            "the output played on after it was stopped: {} frames",
            frames - first
        );
        frames
    }

    pub fn feeds(&self) -> usize {
        self.audio.lock().expect("lock").len()
    }

    /// How often the "device" asked for audio in the middle of a feed and there was
    /// none. What comes after such a moment is faded in (a few milliseconds), so it is
    /// not the feed's own samples: a comparison of samples that fails says with this
    /// whether that is why.
    pub fn ran_dry(&self) -> u64 {
        self.output.underruns()
    }

    /// Audio of the most recent feed.
    pub fn last_feed_audio(&self) -> Vec<f32> {
        self.audio
            .lock()
            .expect("lock")
            .last()
            .map(|(_, pcm)| pcm.clone())
            .unwrap_or_default()
    }

    pub fn total_frames(&self) -> usize {
        self.audio
            .lock()
            .expect("lock")
            .iter()
            .map(|(_, pcm)| pcm.len() / 2)
            .sum()
    }
}

impl<H: PlayerHost> Drop for Rig<H> {
    fn drop(&mut self) {
        self.player.send(Command::Shutdown);
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

pub fn play(tracks: &[TrackId], start_index: usize) -> Command {
    Command::PlayTracks {
        tracks: tracks.to_vec(),
        start_index,
    }
}

pub fn max_abs_diff(a: &[f32], b: &[f32]) -> f32 {
    assert_eq!(a.len(), b.len(), "length mismatch");
    a.iter().zip(b).fold(0f32, |m, (x, y)| m.max((x - y).abs()))
}

/// The song `a` (stereo) going over into the song `b`: the last `overlap` frames of
/// the one mixed with the first of the other, at equal power all the way.
pub fn crossfaded(a: &[f32], b: &[f32], overlap: usize) -> Vec<f32> {
    let head = a.len() - overlap * 2;
    let mut mixed = a[..head].to_vec();
    for i in 0..overlap {
        let turn = (i as f32 + 0.5) / overlap as f32 * std::f32::consts::FRAC_PI_2;
        for channel in 0..2 {
            mixed.push(b[i * 2 + channel] * turn.sin() + a[head + i * 2 + channel] * turn.cos());
        }
    }
    mixed.extend_from_slice(&b[overlap * 2..]);
    mixed
}
