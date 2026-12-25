//! The player driven through random sequences of everything it can be told, and what
//! is heard and said of it held against what must be true whatever the order.
//!
//! The songs of these tests are "coded": every sample frame says which song it is of
//! and which frame of it, so that the sound itself tells what was played, from where to
//! where, and whether anything was left out or came twice (see [`Coded`]).
//!
//! More seeds for a longer search: `ONEUM_MODEL_SEEDS=500 cargo test --test
//! player_model`; a single one again with `ONEUM_MODEL_SEED=17`.
mod net_support;
mod player_support;

use oneum::audio::dsp::ReplayGainMode;
use oneum::audio::output::OutputSettings;
use oneum::audio::peq::builtin_profiles;
use oneum::audio::room::Impulse;
use oneum::audio::upsample::Filter;
use oneum::audio::{Crossfeed, EqSettings, ReplayGainSettings};
use oneum::model::{ReplayGainTags, TrackId};
use oneum::playback::{
    Command, PlayState, PlayableTrack, PlayerConfig, PlayerSnapshot, RepeatMode, SectionRepeat,
    Sound, Sounds,
};
use player_support::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

// ----- songs that say what they are --------------------------------------------------------

const RATE: u32 = 44_100;

/// The samples of frame `at` of the song `code` (below 64), as 16-bit numbers. Quiet, so
/// that two songs mixed stay far from full scale and nothing is limited.
fn code_of(code: u16, at: usize) -> [i16; 2] {
    debug_assert!(code < 64 && at < 64 * 4096);
    [
        (at % 4096) as i16 - 2048,
        ((at / 4096) * 64) as i16 + code as i16 - 2048,
    ]
}

/// The song and the frame a stereo frame that was heard is of, if it is one of a coded
/// song as it is.
fn frame_of(heard: &[f32]) -> Option<(u16, usize)> {
    let whole = |s: f32| {
        let n = s * 32_768.0;
        let near = n.round();
        ((n - near).abs() < 1e-3 && (-2048.0..2048.0).contains(&near))
            .then_some((near as i32 + 2048) as usize)
    };
    let (low, high) = (whole(heard[0])?, whole(heard[1])?);
    Some(((high % 64) as u16, high / 64 * 4096 + low))
}

/// A stretch of a coded song in what was heard: from frame `at` on, `len` frames of the
/// song `code` from its frame `from` on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Run {
    at: usize,
    code: u16,
    from: usize,
    len: usize,
}

/// Finds the stretches of coded songs in `pcm` (stereo). What lies between them is not
/// a song as it is: faded, or two songs mixed.
fn runs_of(pcm: &[f32]) -> Vec<Run> {
    /// (Shorter ones may be chance.)
    const LEAST: usize = 24;
    let mut runs: Vec<Run> = Vec::new();
    let mut now: Option<Run> = None;
    for (at, heard) in pcm.as_chunks::<2>().0.iter().enumerate() {
        let found = frame_of(heard);
        match (&mut now, found) {
            (Some(run), Some((code, frame))) if run.code == code && run.from + run.len == frame => {
                run.len += 1;
            }
            _ => {
                runs.extend(now.take().filter(|run| run.len >= LEAST));
                now = found.map(|(code, from)| Run {
                    at,
                    code,
                    from,
                    len: 1,
                });
            }
        }
    }
    runs.extend(now.take().filter(|run| run.len >= LEAST));
    runs
}

/// A 16-bit WAV file of `frames` (interleaved, `channels` each) at `rate`.
fn write_wav(path: &Path, rate: u32, channels: u16, samples: &[i16]) {
    let data = samples.len() as u32 * 2;
    let mut bytes = Vec::with_capacity(44 + data as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&channels.to_le_bytes());
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&(rate * u32::from(channels) * 2).to_le_bytes());
    bytes.extend_from_slice(&(channels * 2).to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data.to_le_bytes());
    bytes.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
    std::fs::write(path, bytes).expect("write a song");
}

fn write_coded(path: &Path, code: u16, frames: usize) {
    let samples: Vec<i16> = (0..frames).flat_map(|at| code_of(code, at)).collect();
    write_wav(path, RATE, 2, &samples);
}

/// What a track of the tests is, in coded sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Coded {
    code: u16,
    /// Its stretch of the song of that code (all of it, but for the parts of a CUE
    /// sheet).
    from: usize,
    to: usize,
}

impl Coded {
    fn len(&self) -> usize {
        self.to - self.from
    }
}

/// The coded songs, by their track ids: 1 to 10, and 21 to 24 (the parts of one file).
struct World {
    _dir: tempfile::TempDir,
    songs: Vec<(TrackId, Coded, PathBuf)>,
    /// Everything else that can be in a library, as tracks: `(id, path, length in ms)`.
    others: Vec<(TrackId, PathBuf, u64)>,
}

const MISSING: TrackId = 200;
const UNREACHABLE: TrackId = 201;

impl World {
    fn get() -> &'static World {
        static WORLD: OnceLock<World> = OnceLock::new();
        WORLD.get_or_init(World::new)
    }

    fn new() -> World {
        let dir = tempfile::tempdir().expect("a folder for the songs");
        let mut songs = Vec::new();
        let lengths = [
            4_410, 15_435, 22_050, 35_280, 44_100, 44_100, 66_150, 88_200, 132_300, 176_400,
        ];
        for (n, frames) in lengths.into_iter().enumerate() {
            let code = n as u16 + 1;
            let path = dir.path().join(format!("song{code:02}.wav"));
            write_coded(&path, code, frames);
            let whole = Coded {
                code,
                from: 0,
                to: frames,
            };
            songs.push((TrackId::from(code), whole, path));
        }
        // One file of three seconds with four tracks in it (a CUE sheet's; its times are
        // in 75ths of a second, 588 frames each).
        write_coded(&dir.path().join("image.wav"), 20, 132_300);
        let sheet = dir.path().join("image.cue");
        std::fs::write(
            &sheet,
            "FILE \"image.wav\" WAVE\n\
             TRACK 01 AUDIO\n INDEX 01 00:00:00\n\
             TRACK 02 AUDIO\n INDEX 01 00:00:45\n\
             TRACK 03 AUDIO\n INDEX 01 00:00:60\n\
             TRACK 04 AUDIO\n INDEX 01 00:02:00\n",
        )
        .expect("write the sheet");
        let marks = [0, 45 * 588, 60 * 588, 150 * 588, 132_300];
        for part in 0..4 {
            let stretch = Coded {
                code: 20,
                from: marks[part],
                to: marks[part + 1],
            };
            let path = oneum::library::cue::track_path(&sheet, part as u32 + 1);
            songs.push((21 + part as TrackId, stretch, path));
        }
        World {
            others: others(dir.path()),
            _dir: dir,
            songs,
        }
    }

    fn coded(&self, id: TrackId) -> Option<Coded> {
        self.songs
            .iter()
            .find(|(of, ..)| *of == id)
            .map(|(_, coded, _)| *coded)
    }

    /// A library that holds all of it. The songs 5 and 6 are one album, and so are the
    /// parts of the file; every other song is an album of its own.
    fn host(&self) -> TestHost {
        let mut host = TestHost {
            radio_pool: (1..=10).chain(21..=24).collect(),
            ..Default::default()
        };
        let mut add = |id: TrackId, path: &Path, duration_ms: u64| {
            let album_key = match id {
                5 | 6 => 5,
                21..=24 => 21,
                other => other as u64,
            };
            host.tracks.insert(
                id,
                PlayableTrack {
                    path: path.to_path_buf(),
                    replaygain: ReplayGainTags::default(),
                    duration_ms,
                    available: id != UNREACHABLE,
                    sample_rate: 0,
                    bit_depth: None,
                    album_key,
                },
            );
        };
        for (id, coded, path) in &self.songs {
            add(*id, path, ms_of(coded.len()));
        }
        for (id, path, duration_ms) in &self.others {
            add(*id, path, *duration_ms);
        }
        host
    }
}

fn ms_of(frames: usize) -> u64 {
    frames as u64 * 1000 / u64::from(RATE)
}

/// Songs of other formats, rates and numbers of channels, and files that cannot be
/// played (or not to their end).
fn others(dir: &Path) -> Vec<(TrackId, PathBuf, u64)> {
    let mut tracks = Vec::new();
    let mut add = |id: TrackId, path: PathBuf| {
        let length = oneum::audio::decoder::TrackDecoder::open(&path)
            .ok()
            .and_then(|d| {
                let info = d.info();
                Some(info.total_frames? * 1000 / u64::from(info.sample_rate))
            })
            .unwrap_or(1000);
        tracks.push((id, path, length));
    };
    let playable = [
        "gap_a.mp3",
        "gap_b.mp3",
        "gap_a.flac",
        "gap_b.flac",
        "gap_a.ogg",
        "gap_a.opus",
        "gap_b.opus",
        "gap_a.aac.m4a",
        "gap_a.alac.m4a",
        "gap_a.aiff",
        "gap_a.wv",
        "gap_a.mp2",
        "tone_48k.wav",
        "tone_96k_24bit.flac",
        "tone_mono.wav",
        "tone_big_blocks.flac",
        "clusters_48k.mka",
        "silence.ape",
        "truncated.mp3",
        "damaged_middle.flac",
    ];
    for (n, name) in playable.into_iter().enumerate() {
        add(100 + n as TrackId, fixture(name));
    }
    let tone = |frames: usize, channels: usize, rate: f64| -> Vec<i16> {
        (0..frames * channels)
            .map(|n| {
                let turn = (n / channels) as f64 * 440.0 * std::f64::consts::TAU / rate;
                (turn.sin() * 6000.0) as i16
            })
            .collect()
    };
    for (id, rate, channels, frames) in [
        (130, 48_000, 6u16, 33_600usize),
        (131, 8_000, 1, 16_000),
        (132, 192_000, 2, 96_000),
        (133, 22_050, 2, 2_205),
        (134, 44_100, 2, 44_100 * 12),
    ] {
        let path = dir.join(format!("tone{id}.wav"));
        let samples = tone(frames, usize::from(channels), f64::from(rate));
        write_wav(&path, rate, channels, &samples);
        add(id, path);
    }
    // A song of which everything behind its first third is noise: it breaks off there.
    let mut bytes = std::fs::read(fixture("gap_a.flac")).expect("fixture");
    let third = bytes.len() / 3;
    let mut rng = fastrand::Rng::with_seed(3);
    bytes[third..].fill_with(|| rng.u8(..));
    let broken = dir.join("broken.flac");
    std::fs::write(&broken, bytes).expect("write");
    add(140, broken);
    add(141, fixture("garbage.mp3"));
    add(142, fixture("empty.flac"));
    add(MISSING, dir.join("not_there.flac"));
    add(UNREACHABLE, fixture("gap_a.wav"));
    tracks
}

// ----- seeds -------------------------------------------------------------------------------

/// The seeds to run: `default` of them, or as many as `ONEUM_MODEL_SEEDS` says, or the
/// one of `ONEUM_MODEL_SEED`.
fn seeds(default: u64) -> Vec<u64> {
    let number = |name: &str| std::env::var(name).ok().and_then(|n| n.parse::<u64>().ok());
    match number("ONEUM_MODEL_SEED") {
        Some(one) => vec![one],
        None => (1..=number("ONEUM_MODEL_SEEDS").unwrap_or(default)).collect(),
    }
}

/// Runs `test` for each seed, several at a time (they mostly wait for the clock). Every
/// seed is run, and all that failed are told.
fn for_each_seed(default: u64, test: impl Fn(u64) + Sync) {
    let at_once = std::env::var("ONEUM_MODEL_THREADS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(4);
    let left = Mutex::new(seeds(default));
    let failed = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..at_once {
            scope.spawn(|| {
                loop {
                    let next = left.lock().expect("lock").pop();
                    let Some(seed) = next else { break };
                    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        test(seed);
                    }));
                    if let Err(why) = ran {
                        let why = why
                            .downcast_ref::<String>()
                            .cloned()
                            .or_else(|| why.downcast_ref::<&str>().map(ToString::to_string))
                            .unwrap_or_default();
                        eprintln!("seed {seed}: {why}\n");
                        failed.lock().expect("lock").push(seed);
                    }
                }
            });
        }
    });
    let mut failed = failed.into_inner().expect("lock");
    failed.sort_unstable();
    assert!(failed.is_empty(), "failed for the seeds {failed:?}");
}

// ----- everything at once ------------------------------------------------------------------

/// The devices the "system" can send the sound to, as the player is told of them.
fn devices() -> [(String, String); 2] {
    [
        ("speakers".into(), "Speakers".into()),
        ("dac".into(), "DAC".into()),
    ]
}

fn impulse(late: bool) -> Arc<Impulse> {
    // A tap and some ringing behind it; `late`: a response whose peak lies a third of a
    // second in, as one of linear phase has it.
    let before = if late { RATE as usize / 3 } else { 0 };
    let mut frames = vec![0f32; before * 2];
    for n in 0..2_000 {
        let level = 0.5 * (-(n as f32) / 300.0).exp() * if n % 2 == 0 { 1.0 } else { -0.4 };
        frames.extend([level, level * 0.9]);
    }
    Arc::new(Impulse::from_frames("room", RATE, &frames).expect("a response"))
}

fn some_eq(rng: &mut fastrand::Rng) -> EqSettings {
    let mut eq = EqSettings {
        enabled: rng.bool(),
        preamp_db: rng.f32() * 24.0 - 12.0,
        ..Default::default()
    };
    eq.gains_db.fill_with(|| rng.f32() * 24.0 - 12.0);
    eq
}

fn some_output(rng: &mut fastrand::Rng) -> OutputSettings {
    OutputSettings {
        match_sample_rate: rng.bool(),
        exclusive: rng.bool(),
        memory_playback: rng.bool(),
        upsample: rng.bool(),
        filter: [Filter::Sharp, Filter::Slow, Filter::Minimum][rng.usize(..3)],
    }
}

fn some_sound(rng: &mut fastrand::Rng) -> Sound {
    Sound {
        eq: some_eq(rng),
        correction: rng.bool().then(|| builtin_profiles()[0].clone()),
        crossfeed: [Crossfeed::Off, Crossfeed::Light][rng.usize(..2)],
        spatial: rng.bool(),
        output: some_output(rng),
        room: rng.bool().then(|| impulse(false)),
    }
}

/// Everything a player can be told, one at random. `ids`: the queue as it was seen last.
fn some_command(rng: &mut fastrand::Rng, snap: &PlayerSnapshot, pool: &[TrackId]) -> Command {
    let some_tracks = |rng: &mut fastrand::Rng| {
        (0..rng.usize(1..6))
            .map(|_| pool[rng.usize(..pool.len())])
            .collect::<Vec<_>>()
    };
    let some_items = |rng: &mut fastrand::Rng| {
        snap.queue
            .iter()
            .filter(|_| rng.u8(..3) == 0)
            .take(4)
            .map(|i| i.id)
            .collect::<Vec<_>>()
    };
    let length = snap.current.map_or(1000, |c| c.duration_ms.max(1));
    match rng.usize(..56) {
        0..=5 => {
            let tracks = some_tracks(rng);
            let start_index = rng.usize(..tracks.len() + 1);
            Command::PlayTracks {
                tracks,
                start_index,
            }
        }
        6 | 7 => Command::PlayNext(some_tracks(rng)),
        8 | 9 => Command::Enqueue(some_tracks(rng)),
        10 | 11 => match snap.queue.len() {
            0 => Command::JumpTo(rng.u64(..9)),
            n => Command::JumpTo(snap.queue[rng.usize(..n)].id),
        },
        12 => Command::RemoveItems(some_items(rng)),
        13 => Command::MoveItems {
            ids: some_items(rng),
            to_index: rng.usize(..9),
        },
        14 if rng.bool() => Command::ClearQueue,
        15 | 16 => Command::Play,
        17 => Command::Pause,
        18 => Command::TogglePlayPause,
        19 => Command::Stop,
        20 | 21 => Command::Next,
        22 | 23 => Command::Previous,
        24 => Command::SeekTo(rng.u64(..length + 500)),
        // (Right before the end, and at it.)
        25 => Command::SeekTo(length.saturating_sub(rng.u64(..40))),
        26 => Command::SeekRelative(rng.i64(-4_000..4_000)),
        27 => Command::SetVolume([rng.f32(), 1.0, 0.0, f32::NAN][rng.usize(..4)]),
        28 | 29 => Command::SetShuffle(rng.bool()),
        30 => Command::SetShuffleByAlbum(rng.bool()),
        31 => Command::SetShuffleByRating(rng.bool()),
        32 | 33 => {
            Command::SetRepeat([RepeatMode::Off, RepeatMode::All, RepeatMode::One][rng.usize(..3)])
        }
        34 => Command::SetReplayGain(ReplayGainSettings {
            mode: [
                ReplayGainMode::Off,
                ReplayGainMode::Track,
                ReplayGainMode::Album,
            ][rng.usize(..3)],
            preamp_db: rng.f32() * 12.0 - 6.0,
            prevent_clipping: rng.bool(),
        }),
        35 => Command::SetEq(some_eq(rng)),
        36 => Command::SetCrossfeed([Crossfeed::Off, Crossfeed::Light][rng.usize(..2)]),
        37 => Command::SetCorrection(rng.bool().then(|| builtin_profiles()[0].clone())),
        38 => Command::SetRoom(rng.bool().then(|| impulse(rng.bool()))),
        39 => Command::SetSpatial(rng.bool()),
        40 => Command::SetRadio(rng.bool()),
        41 => Command::SetResumeLongTracks(rng.bool()),
        42 | 43 => Command::SetStopAfterCurrent(rng.u8(..3) > 0),
        44 | 45 => Command::MarkSection,
        46 => Command::ClearSection,
        47 | 48 => Command::SetCrossfade([0, 1, 2, 4, 12][rng.usize(..5)]),
        49 => Command::SetSpeed([50, 75, 100, 125, 200, 999][rng.usize(..6)]),
        50 => Command::SetSleepTimer(match rng.u8(..3) {
            0 => None,
            _ => Some(Duration::from_millis(rng.u64(..5_500))),
        }),
        51 => Command::SetOutput(some_output(rng)),
        52 => Command::SetOutputDevice(rng.bool().then(|| "dac".to_string())),
        53 => Command::SetSounds(Arc::new(Sounds {
            shared: some_sound(rng),
            own: match rng.bool() {
                true => vec![("dac".to_string(), some_sound(rng))],
                false => Vec::new(),
            },
        })),
        54 => [
            Command::RetryOutput,
            Command::SystemWillSleep,
            Command::SaveSession,
            Command::CurrentSongChanged,
        ][rng.usize(..4)]
        .clone(),
        _ => Command::LibraryChanged,
    }
}

/// What must hold of anything the player says of itself.
fn check_snapshot(s: &PlayerSnapshot) -> Result<(), String> {
    match (s.queue_index, s.current) {
        (Some(i), Some(c))
            if s.queue.get(i).map(|q| (q.id, q.track)) != Some((c.item_id, c.track_id)) =>
        {
            return Err(format!(
                "the current song is not the queue's: {i} {c:?} {:?}",
                s.queue
            ));
        }
        (Some(_), Some(_)) | (None, None) => {}
        other => return Err(format!("a current song without a place: {other:?}")),
    }
    let mut ids: Vec<u64> = s.queue.iter().map(|i| i.id).collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.len() != s.queue.len() {
        return Err(format!("an item twice in the queue: {:?}", s.queue));
    }
    // (The last song taken out while it is on leaves the ones before it, and none is on.)
    if s.queue_index.is_none() != (s.state == PlayState::Idle) {
        return Err(format!(
            "{:?} at {:?} of {}",
            s.state,
            s.queue_index,
            s.queue.len()
        ));
    }
    if !(0.0..=1.0).contains(&s.volume) {
        return Err(format!("volume {}", s.volume));
    }
    if let Some(section) = s.section {
        let to = section.to_ms.unwrap_or(u64::MAX);
        if s.current.is_none() || section.from_ms + 500 > to {
            return Err(format!("the section {section:?} of {:?}", s.current));
        }
    }
    Ok(())
}

/// A song is never said to be at a place behind its end; but for the moment in which the
/// output is in the next one already and the player has not looked yet. (The rig plays
/// some six times as fast as a clock, and a library that takes long makes it long.)
fn comes_to_a_place_in_the_song(rig: &Rig) -> Result<(), String> {
    let beyond = |s: &PlayerSnapshot| {
        s.current
            .is_some_and(|c| c.duration_ms > 0 && s.position_ms > c.duration_ms + 50)
    };
    wait_for(rig, Duration::from_secs(3), |s| !beyond(s))
        .map(drop)
        .map_err(|s| format!("at {} of {:?} ({:?})", s.position_ms, s.current, s.state))
}

/// What the player says once it has heard everything it was told so far: it is told
/// a volume nobody else sets, and says so when it has come to that.
fn heard_out(rig: &Rig, mark: &mut u32) -> PlayerSnapshot {
    *mark += 1;
    let volume = 0.5 + (*mark % 4_000) as f32 / 10_000.0;
    rig.send(Command::SetVolume(volume));
    match wait_for(rig, Duration::from_secs(10), |s| s.volume == volume) {
        Ok(s) => s,
        Err(s) => panic!("the player does not answer: {s:?}"),
    }
}

/// Whether the player means to be silent.
fn is_quiet(state: PlayState) -> bool {
    matches!(
        state,
        PlayState::Idle | PlayState::Paused | PlayState::Ended | PlayState::Error
    )
}

/// How many threads this process has (0: not known here).
fn threads() -> usize {
    if cfg!(target_os = "macos") {
        let ps = std::process::Command::new("ps")
            .args(["-M", "-p", &std::process::id().to_string()])
            .output();
        ps.map_or(0, |o| o.stdout.iter().filter(|b| **b == b'\n').count())
    } else {
        std::fs::read_dir("/proc/self/task").map_or(0, Iterator::count)
    }
}

/// Everything the player can be told, in random order and at random moments, over songs
/// of every kind and files that are no songs. While it goes on, what the player says of
/// itself is consistent, nothing sounds that should not, and it goes on answering. And
/// afterwards, with everything switched off again, a queue of good songs plays through
/// to its end: every sample of it, once, in order, and each song counted as one play.
#[test]
fn a_storm_of_everything_leaves_a_player_that_plays() {
    let threads_before = threads();
    for_each_seed(8, storm);
    if threads_before > 0 {
        // (The decode threads are not waited for by the player: they end on their own.)
        let deadline = Instant::now() + Duration::from_secs(20);
        while threads() > threads_before {
            assert!(
                Instant::now() < deadline,
                "threads left behind: {} and {threads_before} before",
                threads()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn storm(seed: u64) {
    let world = World::get();
    let mut rng = fastrand::Rng::with_seed(seed.wrapping_mul(0x9E37_79B9));
    let mut host = world.host();
    for id in 1..=10 {
        host.stars.insert(id, (id % 6) as u8);
    }
    for (id, track) in &mut host.tracks {
        if rng.u8(..3) == 0 {
            track.replaygain = ReplayGainTags {
                track_gain_db: Some(rng.f32() * 24.0 - 14.0),
                track_peak: rng.bool().then(|| rng.f32()),
                album_gain_db: rng.bool().then(|| rng.f32() * 12.0 - 9.0),
                album_peak: rng.bool().then(|| rng.f32()),
            };
        }
        if *id < 100 && rng.bool() {
            track.sample_rate = RATE;
        }
    }
    let coded: Vec<TrackId> = world.songs.iter().map(|(id, ..)| *id).collect();
    let all: Vec<TrackId> = coded
        .iter()
        .copied()
        .chain(world.others.iter().map(|(id, ..)| *id))
        .collect();
    // (Some storms are over good songs alone: they get further into them.)
    let pool = if rng.u8(..3) == 0 { &coded } else { &all };
    let device = Arc::new(Mutex::new(devices()[0].clone()));
    let config = PlayerConfig {
        default_volume: 1.0,
        crossfade_secs: [0, 0, 3][rng.usize(..3)],
        speed_percent: [100, 100, 150][rng.usize(..3)],
        spatial: rng.u8(..4) == 0,
        radio: rng.u8(..4) == 0,
        reroute_settle: Duration::from_millis(150),
        ..Default::default()
    };
    let (given, routed) = (device.clone(), rng.bool());
    let rig = Rig::start_from(host, config, move |engine| {
        engine.set_offline_device(given);
        engine.set_offline_rates(&[44_100, 48_000, 88_200, 96_000, 192_000]);
        engine.set_offline_routed(routed.then_some(true));
    });
    rig.keep_audio.store(false, Ordering::Relaxed);
    let mut said: Vec<String> = Vec::new();
    let (mut on_the_phone, mut busy_since) = (false, None::<Instant>);
    let mut mark = 0;
    let steps = rng.usize(30..160);
    for step in 0..steps {
        let snap = rig.player.snapshot();
        let what = match rng.usize(..64) {
            0 => {
                rig.signals.signal_lost();
                "the device is lost".to_string()
            }
            1 => {
                rig.signals.signal_invalidated();
                "the stream is invalid".to_string()
            }
            2 => {
                *device.lock().expect("lock") = devices()[rng.usize(..2)].clone();
                "another device".to_string()
            }
            3 | 4 if !on_the_phone => {
                on_the_phone = true;
                rig.host.silenced.store(true, Ordering::Relaxed);
                rig.send(Command::Interrupted);
                "a call".to_string()
            }
            3..=5 if on_the_phone => {
                on_the_phone = false;
                rig.host.silenced.store(false, Ordering::Relaxed);
                rig.send(Command::InterruptionOver { resume: rng.bool() });
                "the call is over".to_string()
            }
            6 => {
                // A song is gone, or was taken into another; or they are all back.
                let mut gone = rig.host.gone.lock().expect("lock");
                match rng.u8(..3) {
                    0 => gone.clear(),
                    1 => drop(gone.insert(pool[rng.usize(..pool.len())], None)),
                    _ => {
                        let into = pool[rng.usize(..pool.len())];
                        gone.insert(pool[rng.usize(..pool.len())], Some(into));
                    }
                }
                let what = format!("the library: {gone:?}");
                drop(gone);
                rig.send(Command::LibraryChanged);
                what
            }
            7 => {
                let mut away = rig.host.away.lock().expect("lock");
                if away.is_empty() {
                    away.extend(pool.iter().filter(|_| rng.bool()));
                } else {
                    away.clear();
                }
                format!("away: {away:?}")
            }
            8 => {
                // (Not every look, and as fast as a clock meanwhile and not six times as
                // fast: a song of a tenth of a second that is repeated would go by faster
                // than it can be looked up, and the player fall behind ever further.)
                let ms = rng.u64(..30);
                let pace = if ms > 5 { 12 } else { 2 };
                rig.pace_ms.store(pace, Ordering::Relaxed);
                let looks = AtomicU64::new(0);
                *rig.host.on_lookup.lock().expect("lock") = (ms > 5).then(|| -> LookupHook {
                    Box::new(move |_| {
                        if looks.fetch_add(1, Ordering::Relaxed) % 16 == 15 {
                            std::thread::sleep(Duration::from_millis(ms));
                        }
                    })
                });
                format!("the library takes {ms}")
            }
            9 => {
                let fails = rng.bool();
                rig.host.fail_saves.store(fails, Ordering::Relaxed);
                format!("saving fails: {fails}")
            }
            _ => {
                let command = some_command(&mut rng, &snap, pool);
                let mut what = format!("{command:?}");
                what.truncate(200);
                rig.send(command);
                what
            }
        };
        said.push(format!("{step}: {what}"));
        let wait = [0, 0, 1, 5, 20, 60, 200][rng.usize(..7)];
        std::thread::sleep(Duration::from_millis(rng.u64(..=wait)));

        let story = || said[said.len().saturating_sub(25)..].join("\n  ");
        let s = rig.player.snapshot();
        let right = check_snapshot(&s).and_then(|()| comes_to_a_place_in_the_song(&rig));
        if let Err(why) = right {
            panic!("{why}\n  {}", story());
        }
        assert_eq!(
            rig.blocks.bad.load(Ordering::Relaxed),
            0,
            "no samples\n  {}",
            story()
        );
        // What is paused, over or not allowed is silent: from the second block on that
        // is asked for after it was said (the first may hold the fade).
        if is_quiet(s.state) && rng.bool() {
            let s = heard_out(&rig, &mut mark);
            let from = rig.blocks.count.load(Ordering::Acquire);
            std::thread::sleep(Duration::from_millis(12));
            let last = rig.blocks.last_sound.load(Ordering::Relaxed);
            assert!(
                !is_quiet(s.state) || last <= from + 2,
                "{:?}, and there is sound {} blocks later ({} now)\n  {}",
                s.state,
                last.saturating_sub(from),
                rig.blocks.count.load(Ordering::Relaxed) - from,
                story()
            );
            assert!(
                !on_the_phone || is_quiet(s.state),
                "{:?} during a call\n  {}",
                s.state,
                story()
            );
        }
        // Nothing takes long here: a song that is asked for comes.
        match s.state {
            PlayState::Loading | PlayState::Seeking => {
                let since = *busy_since.get_or_insert_with(Instant::now);
                assert!(
                    since.elapsed() < Duration::from_secs(10),
                    "nothing comes of it: {s:?}\n  {}",
                    story()
                );
            }
            _ => busy_since = None,
        }
    }

    // Everything as it is when the app is new, and an empty queue.
    *rig.host.on_lookup.lock().expect("lock") = None;
    rig.pace_ms.store(2, Ordering::Relaxed);
    rig.host.silenced.store(false, Ordering::Relaxed);
    rig.host.fail_saves.store(false, Ordering::Relaxed);
    rig.host.gone.lock().expect("lock").clear();
    rig.host.away.lock().expect("lock").clear();
    *device.lock().expect("lock") = devices()[0].clone();
    for command in [
        Command::InterruptionOver { resume: false },
        Command::ClearQueue,
        Command::SetSounds(Arc::new(Sounds::default())),
        Command::SetShuffle(false),
        Command::SetShuffleByAlbum(false),
        Command::SetShuffleByRating(false),
        Command::SetRepeat(RepeatMode::Off),
        Command::SetRadio(false),
        Command::SetCrossfade(0),
        Command::SetSpeed(100),
        Command::SetSleepTimer(None),
        Command::SetReplayGain(ReplayGainSettings::default()),
        Command::SetResumeLongTracks(false),
        Command::SetOutputDevice(None),
        // (With it goes what is still to be told of the songs heard so far.)
        Command::SaveSession,
    ] {
        rig.send(command);
    }
    let story = || said.join("\n  ");
    let s = heard_out(&rig, &mut mark);
    assert_eq!(
        s.state,
        PlayState::Idle,
        "with an empty queue\n  {}",
        story()
    );
    rig.send(Command::SetVolume(1.0));
    // (The fade of what sounded last, and the volume on its way.)
    std::thread::sleep(Duration::from_millis(60));
    rig.host.plays.lock().expect("lock").clear();
    rig.host.listened.lock().expect("lock").clear();
    rig.audio.lock().expect("lock").clear();
    rig.keep_audio.store(true, Ordering::Relaxed);
    let queue: Vec<TrackId> = (0..rng.usize(2..7))
        .map(|_| coded[rng.usize(..coded.len())])
        .collect();
    rig.send(play(&queue, 0));
    if let Err(s) = wait_for(&rig, Duration::from_secs(60), |s| {
        s.state == PlayState::Ended
    }) {
        panic!("{queue:?} does not play to its end: {s:?}\n  {}", story());
    }
    assert_eq!(rig.host.plays(), queue, "each a play, once\n  {}", story());
    let audio = rig.audio.lock().expect("lock").clone();
    let heard: Vec<Run> = audio.iter().flat_map(|(_, pcm)| runs_of(pcm)).collect();
    let told = rig.host.listened();
    let lengths: Vec<(TrackId, u64)> = queue
        .iter()
        .map(|id| (*id, ms_of(world.coded(*id).expect("coded").len())))
        .collect();
    assert!(
        all_heard_whole(&lengths, &told),
        "played: {lengths:?}, listened to: {told:?}\n  {}",
        story()
    );
    if rig.ran_dry() == 0 {
        let expected: Vec<(u16, usize, usize)> = joined(world, &queue);
        let got: Vec<_> = heard.iter().map(|r| (r.code, r.from, r.len)).collect();
        assert_eq!(got, expected, "what is heard of {queue:?}\n  {}", story());
    }
    // And it goes when it is told to.
    let asked = Instant::now();
    drop(rig);
    assert!(
        asked.elapsed() < Duration::from_secs(3),
        "it took {:?} to end\n  {}",
        asked.elapsed(),
        said.join("\n  ")
    );
}

/// The stretches of coded songs a gapless queue of them is heard as. (Parts of a file
/// that follow each other in it are one stretch.)
fn joined(world: &World, queue: &[TrackId]) -> Vec<(u16, usize, usize)> {
    let mut runs: Vec<(u16, usize, usize)> = Vec::new();
    for id in queue {
        let song = world.coded(*id).expect("a coded song");
        match runs.last_mut() {
            Some((code, from, len)) if *code == song.code && *from + *len == song.from => {
                *len += song.len();
            }
            _ => runs.push((song.code, song.from, song.len())),
        }
    }
    runs
}

/// Whether what the host was `told` of how long each play was listened to says that
/// these songs (`(id, length in ms)`) were heard whole, one after the other. (It is
/// told more than once of one play, each time with all of it so far.)
fn all_heard_whole(songs: &[(TrackId, u64)], told: &[(TrackId, u64)]) -> bool {
    let mut told = told.iter();
    let whole = songs.iter().all(|(id, length)| {
        told.by_ref()
            .take_while(|(of, ms)| of == id && *ms <= length + 1)
            .any(|(_, ms)| ms + 1 >= *length)
    });
    whole && told.next().is_none()
}

/// [`wait_for`] for something that depends on the place in the song: that is told anew
/// only now and then while nothing happens, so the player is made to tell it.
fn wait_asking(
    rig: &Rig,
    up_to: Duration,
    cond: impl Fn(&PlayerSnapshot) -> bool,
) -> Result<PlayerSnapshot, Box<PlayerSnapshot>> {
    let deadline = Instant::now() + up_to;
    let mut mark = rig.player.snapshot().replaygain.preamp_db;
    loop {
        // (Changes nothing while no gain is applied.)
        mark += 0.001;
        rig.send(Command::SetReplayGain(ReplayGainSettings {
            preamp_db: mark,
            ..Default::default()
        }));
        let snap = wait_for(rig, up_to, |s| s.replaygain.preamp_db == mark)?;
        if cond(&snap) {
            return Ok(snap);
        }
        if Instant::now() >= deadline {
            return Err(Box::new(snap));
        }
        std::thread::sleep(Duration::from_millis(3));
    }
}

/// Waits until the player says so; what it says instead when it does not in time.
fn wait_for(
    rig: &Rig,
    up_to: Duration,
    cond: impl Fn(&PlayerSnapshot) -> bool,
) -> Result<PlayerSnapshot, Box<PlayerSnapshot>> {
    let deadline = Instant::now() + up_to;
    loop {
        let snap = rig.player.snapshot();
        if cond(&snap) {
            return Ok(snap);
        }
        if Instant::now() >= deadline {
            return Err(Box::new(snap));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

// ----- the player thread is late -----------------------------------------------------------

/// Waits until the output has taken `frames` of the feed that plays.
fn wait_for_frames(rig: &Rig, frames: u64) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while rig.output.position().1 < frames {
        assert!(Instant::now() < deadline, "it does not play to {frames}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// What was heard so far, as stretches of coded songs.
fn heard_by(rig: &Rig) -> Vec<Run> {
    let audio = rig.audio.lock().expect("lock").clone();
    audio.iter().flat_map(|(_, pcm)| runs_of(pcm)).collect()
}

/// A player whose thread is held up (by a library that takes its time, on a machine that
/// is busy) while the song 7 goes over into the song 10, until half a second of that was
/// played. `then`: what it finds when it goes on.
fn held_up_at_the_joint(then: impl FnOnce(&Rig)) -> Rig {
    let rig = Rig::start(World::get().host());
    rig.send(play(&[7, 10], 0));
    // (Past here the next song is in the feed, and the player knows.)
    wait_for_frames(&rig, 48_000);
    let (output, held) = (rig.output.clone(), Arc::new(AtomicBool::new(false)));
    let is_held = held.clone();
    *rig.host.on_lookup.lock().expect("lock") = Some(Box::new(move |_| {
        held.store(true, Ordering::Release);
        while output.position().1 < 66_150 + 22_050 {
            std::thread::sleep(Duration::from_millis(1));
        }
    }));
    // (A song added at the end is looked up: there it is held up.)
    rig.send(Command::Enqueue(vec![1]));
    while !is_held.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(1));
    }
    then(&rig);
    rig.wait("the next song", |s| Rig::track(s) == Some(10));
    *rig.host.on_lookup.lock().expect("lock") = None;
    rig
}

/// After [`held_up_at_the_joint`]: the first song was heard once and whole, and the next
/// one from its beginning and then on from where it was, not from its beginning again.
fn check_the_next_song_goes_on(rig: &Rig) {
    rig.wait("the end", |s| s.state == PlayState::Ended);
    assert_eq!(rig.host.plays(), [7, 10, 1]);
    let heard = heard_by(rig);
    let [first, before, after, last] = heard[..] else {
        panic!("one song, the next in two parts, the last: {heard:?}");
    };
    assert_eq!((first.code, first.from, first.len), (7, 0, 66_150));
    assert_eq!((before.code, before.from), (10, 0));
    // (What the output went on with while the new feed was made ready comes again.)
    assert_eq!((after.code, after.from + after.len), (10, 176_400));
    assert!(after.from >= 22_050, "started over at {}", after.from);
    assert_eq!((last.code, last.from, last.len), (1, 0, 4_410));
}

/// What the player is told while it is late starts the feed over at the place the song
/// is at. That is the song that plays, not the one that has ended meanwhile: the player
/// looks at where the output has got to before it does as it is told. It did not: the
/// ended song was "started over" behind its end, and with it the next one from its
/// beginning, which was heard twice.
#[test]
fn what_is_told_right_after_a_song_began_is_for_that_song() {
    let rig = held_up_at_the_joint(|rig| {
        rig.send(Command::SetOutput(OutputSettings {
            exclusive: true,
            ..Default::default()
        }));
    });
    check_the_next_song_goes_on(&rig);
}

/// The same with an output that has to be opened anew (its format was changed), and
/// with one that is gone: then "play" goes on with the song that was heard last.
#[test]
fn an_output_that_ends_right_after_a_song_began_ends_in_that_song() {
    let rig = held_up_at_the_joint(|rig| rig.signals.signal_invalidated());
    check_the_next_song_goes_on(&rig);

    let rig = held_up_at_the_joint(|rig| rig.signals.signal_lost());
    let lost = rig.wait("the notice", |s| s.device_lost);
    assert_eq!(Rig::track(&lost), Some(10), "{lost:?}");
    assert!((500..4_000).contains(&lost.position_ms), "{lost:?}");
    rig.send(Command::Play);
    check_the_next_song_goes_on(&rig);
}

// ----- nothing that is set while songs play moves them --------------------------------------

/// [`for_each_seed`] for a test that cannot tell anything of some of them, which must not
/// be most of them: it would pass without having looked at anything.
fn most_seeds_tell_something(default: u64, test: impl Fn(u64) -> bool + Sync) {
    let (told, all) = (AtomicU64::new(0), AtomicU64::new(0));
    for_each_seed(default, |seed| {
        let tells = test(seed);
        all.fetch_add(1, Ordering::Relaxed);
        told.fetch_add(u64::from(tells), Ordering::Relaxed);
    });
    let (told, all) = (told.into_inner(), all.into_inner());
    println!("{told} of {all} told something");
    assert!(all < 8 || told * 3 >= all, "{told} of {all} told something");
}

/// A queue of coded songs, each of them once, as one line of frames: where each song
/// begins on it when they are played one after the other by themselves.
struct Line {
    songs: Vec<(Coded, usize)>,
    total: usize,
}

impl Line {
    fn new(queue: &[TrackId], crossfade_secs: u8) -> Line {
        let world = World::get();
        let host = world.host();
        let mut songs: Vec<(Coded, usize)> = Vec::new();
        let mut total = 0;
        for (n, id) in queue.iter().enumerate() {
            let song = world.coded(*id).expect("a coded song");
            if n > 0 {
                let (one, other) = (&host.tracks[&queue[n - 1]], &host.tracks[id]);
                let fade = (u64::from(crossfade_secs) * 1000)
                    .min(one.duration_ms / 2)
                    .min(other.duration_ms / 2);
                if fade >= 500 && one.album_key != other.album_key {
                    total -= fade as usize * RATE as usize / 1000;
                }
            }
            songs.push((song, total));
            total += song.len();
        }
        Line { songs, total }
    }

    /// Where on the line the frame `at` of the song `code` is, and in which song.
    fn place(&self, code: u16, at: usize) -> Option<(usize, usize)> {
        self.songs
            .iter()
            .position(|(song, _)| song.code == code && (song.from..song.to).contains(&at))
            .map(|n| (n, self.songs[n].1 + at - self.songs[n].0.from))
    }

    /// The song that is on at the place `at` of the line (where two are mixed: the one
    /// that begins).
    fn song_at(&self, at: i64) -> usize {
        let begun = |(_, from): &&(Coded, usize)| *from as i64 <= at;
        self.songs.iter().take_while(begun).count().max(1) - 1
    }
}

/// What was heard of a [`Line`], one feed after the other: how many frames there were
/// of each, and the place on the line its first one is of, if anything of it can be
/// told. Within a feed the line is gone along frame by frame, whatever was done to the
/// sound meanwhile: that is checked here.
fn feeds_on(line: &Line, rig: &Rig, story: &dyn Fn() -> String) -> Vec<(u16, usize, Option<i64>)> {
    let audio = rig.audio.lock().expect("lock").clone();
    audio
        .iter()
        .map(|(epoch, pcm)| {
            let runs = runs_of(pcm);
            let mut starts = runs.iter().map(|run| {
                let (_, place) = line
                    .place(run.code, run.from)
                    .unwrap_or_else(|| panic!("{run:?} is not in the queue\n  {}", story()));
                place as i64 - run.at as i64
            });
            let first = starts.next();
            assert!(
                starts.all(|start| Some(start) == first),
                "feed {epoch} leaves the line: {runs:?}\n  {}",
                story()
            );
            // (Of a feed that begins and ends within one block the rig cannot tell where
            // in the block it was.)
            let frames = pcm.len() / 2;
            (*epoch, frames, first.filter(|_| frames > 600))
        })
        .collect()
}

/// Everything that may be set, switched on and off again, or edited in the queue behind
/// the song that plays, at random moments of a few songs played one after the other:
/// all of it is heard, once and in order, with the joints (gapless or crossfaded) where
/// they belong. Where the feed has to be started over (another way of using the output),
/// it goes on at the place the song was at when it was told.
#[test]
fn what_is_set_while_songs_play_moves_nothing() {
    most_seeds_tell_something(16, nothing_moves);
}

/// (Whether it tells anything: see `in_between`.)
fn nothing_moves(seed: u64) -> bool {
    let world = World::get();
    let mut rng = fastrand::Rng::with_seed(seed.wrapping_mul(0x9E37_79B9) ^ 0x5a5a);
    let mut queue: Vec<TrackId> = (3..=10).chain(21..=24).collect();
    rng.shuffle(&mut queue);
    if rng.bool() {
        // (The songs of an album, and the parts of a file, in their order.)
        queue.retain(|id| ![5, 6, 21, 22, 23, 24].contains(id));
        queue.truncate(2);
        let at = rng.usize(..=2);
        let album: &[TrackId] = if rng.bool() {
            &[5, 6]
        } else {
            &[21, 22, 23, 24]
        };
        queue.splice(at..at, album.iter().copied());
    }
    queue.truncate(5);
    let spare: TrackId = (3..=10).find(|id| !queue.contains(id)).expect("a song");
    let crossfade = [0, 0, 1, 2, 4][rng.usize(..5)];
    let line = Line::new(&queue, crossfade);
    let config = PlayerConfig {
        default_volume: 1.0,
        crossfade_secs: crossfade,
        ..Default::default()
    };
    let rig = Rig::start_from(world.host(), config, |_| {});
    let mut said: Vec<String> = vec![format!("{queue:?}, crossfade {crossfade}")];
    rig.send(play(&queue, 0));
    /// What was told, and what the output was at (`(feed, frames)`) before and after.
    struct Told {
        before: (u16, u64),
        after: (u16, u64),
        there_and_back: bool,
        /// The feed is started over for it, whatever else is the case.
        starts_over: bool,
    }
    let mut told: Vec<Told> = Vec::new();
    let (mut settings, mut mark, mut paused) = (OutputSettings::default(), 0f32, false);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        std::thread::sleep(Duration::from_millis(rng.u64(..60)));
        let s = rig.player.snapshot();
        if s.state == PlayState::Ended {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "it does not end: {s:?}\n  {}",
            said.join("\n  ")
        );
        let before = rig.output.position();
        let items = || s.queue.iter().map(|i| i.id).collect::<Vec<_>>();
        let mut there_and_back = false;
        let kind = rng.usize(..16);
        let starts_over = kind <= 3;
        let commands = match kind {
            0 | 1 => {
                settings.exclusive = !settings.exclusive;
                vec![Command::SetOutput(settings)]
            }
            2 => vec![Command::SetOutputDevice(rng.bool().then(|| "dac".into()))],
            3 => {
                rig.signals.signal_invalidated();
                Vec::new()
            }
            4 => {
                there_and_back = true;
                let mode = [RepeatMode::One, RepeatMode::All][rng.usize(..2)];
                vec![
                    Command::SetRepeat(mode),
                    Command::SetRepeat(RepeatMode::Off),
                ]
            }
            5 => {
                there_and_back = true;
                vec![
                    Command::SetStopAfterCurrent(true),
                    Command::SetStopAfterCurrent(false),
                ]
            }
            6 => {
                there_and_back = true;
                let next_id = items().into_iter().max().unwrap_or(0) + 1;
                vec![
                    Command::PlayNext(vec![spare]),
                    Command::RemoveItems((next_id..next_id + 200).collect()),
                ]
            }
            7 => {
                there_and_back = true;
                vec![Command::SetShuffle(true), Command::SetShuffle(false)]
            }
            // (For a moment: while the sound is another one nothing can be told of it.)
            8 => vec![Command::SetEq(some_eq(&mut rng))],
            9 => vec![Command::SetCrossfeed(Crossfeed::Light)],
            10 => vec![Command::SetCorrection(Some(builtin_profiles()[0].clone()))],
            11 | 12 => vec![Command::SetVolume(rng.f32())],
            13 => vec![
                Command::SetResumeLongTracks(rng.bool()),
                Command::CurrentSongChanged,
            ],
            // (Not in the last song: it may be over by now, and Play would start the
            // queue that ended again.)
            14 if s.queue_index.is_some_and(|at| at + 1 < queue.len()) => {
                paused = true;
                vec![Command::Pause]
            }
            _ => vec![Command::LibraryChanged, Command::SaveSession],
        };
        said.push(
            format!(
                "at {before:?} {:?} {:?}: {commands:?}",
                s.state, s.queue_index
            )
            .chars()
            .take(200)
            .collect(),
        );
        for command in commands {
            rig.send(command);
        }
        if paused && rng.u8(..3) > 0 {
            paused = false;
            rig.send(Command::Play);
        }
        std::thread::sleep(Duration::from_millis(rng.u64(..8)));
        for command in [
            Command::SetEq(EqSettings::default()),
            Command::SetCrossfeed(Crossfeed::Off),
            Command::SetCorrection(None),
            Command::SetVolume(1.0),
        ] {
            rig.send(command);
        }
        // (Heard, once this is: it changes nothing while no gain is applied.)
        mark += 0.001;
        rig.send(Command::SetReplayGain(ReplayGainSettings {
            preamp_db: mark,
            ..Default::default()
        }));
        let heard = wait_for(&rig, Duration::from_secs(10), |s| {
            s.replaygain.preamp_db == mark
        });
        assert!(heard.is_ok(), "no answer\n  {}", said.join("\n  "));
        let after = rig.output.position();
        told.push(Told {
            before,
            after,
            there_and_back,
            starts_over,
        });
    }
    let story = || said.join("\n  ");
    let feeds = feeds_on(&line, &rig, &story);
    // Where on the line a frame of a feed was, as far as that is known: exactly, or not
    // further on than this (a feed is not started over ahead of where the last one was).
    let place = |(epoch, frames): (u16, u64)| {
        let (_, _, start) = feeds.iter().find(|(of, ..)| *of == epoch)?;
        start.map(|start| start + frames as i64)
    };
    let at_most = |(epoch, frames): (u16, u64)| {
        let mut at = 0;
        for (of, len, start) in &feeds {
            at = start.unwrap_or(at);
            if *of == epoch {
                break;
            }
            at += *len as i64;
        }
        at + frames as i64
    };
    // A song that ended between "repeat this" and "do not" was repeated, rightly: such a
    // run says nothing.
    let in_between = told.iter().filter(|t| t.there_and_back).any(|t| {
        // (A block may be under way, and what is told is told a moment later. And what
        // is behind an unknown beginning may be some way less far on.)
        let slack = if place(t.before).is_some() {
            600
        } else {
            12_000
        };
        line.song_at(at_most(t.before) - slack) != line.song_at(at_most(t.after) + 1_200)
    });
    if in_between {
        return false;
    }
    assert_eq!(rig.host.plays(), queue, "each a play, once\n  {}", story());
    let ran_dry = rig.ran_dry();
    // (Of the block in which the output goes over to a new feed the rig does not keep
    // what was still of the old one; and places are told in milliseconds.)
    const LOST: i64 = 512;
    const MS: i64 = 45;
    // (An output that ends goes on for its fade behind the place that was taken then,
    // and for the block that is under way.)
    const FADE: i64 = 265 + 512;
    let mut known: Option<(i64, usize, i64)> = None;
    for (n, (epoch, frames, start)) in feeds.iter().enumerate() {
        let Some(start) = *start else {
            if let Some((_, since, joints)) = &mut known {
                *since += frames;
                *joints += 1;
            }
            continue;
        };
        if n == 0 {
            assert_eq!(start, 0, "the first song begins later\n  {}", story());
        }
        if let Some((from, len, joints)) = known {
            let end = from + len as i64;
            assert!(
                start <= end + (LOST + MS) * joints,
                "feed {epoch} leaves out {} frames ({feeds:?})\n  {}",
                start - end,
                story()
            );
        }
        // Where the feed before it was when this one was asked for.
        let asked = told
            .iter()
            .filter(|t| n > 0 && t.starts_over && t.before.0 == feeds[n - 1].0)
            .filter_map(|t| place(t.before))
            .max();
        if let Some(asked) = asked {
            assert!(
                start >= asked - MS - FADE,
                "feed {epoch} goes back to {start}, it was at {asked} when it was told \
                 ({feeds:?})\n  {}",
                story()
            );
        }
        known = Some((start, *frames, 1));
    }
    // (Where the output ran dry, the few frames it was faded with count twice.)
    if let Some((_, frames, Some(start))) = feeds.last()
        && ran_dry == 0
    {
        let end = start + *frames as i64;
        assert_eq!(end, line.total as i64, "the end ({feeds:?})\n  {}", story());
    }
    true
}

// ----- how a song ends, with everything that has a say in it --------------------------------

/// A stretch of one coded song in one feed, however often it was interrupted by another
/// sound (two songs mixed): the output frame at which the song's first frame was or
/// would have been, and the first and last frame of it that were heard as they are.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Stretch {
    feed: usize,
    code: u16,
    begins: i64,
    from: usize,
    to: usize,
}

/// What was heard, as stretches; and how long each feed was.
fn stretches(rig: &Rig) -> (Vec<Stretch>, Vec<usize>) {
    let audio = rig.audio.lock().expect("lock").clone();
    let mut heard: Vec<Stretch> = Vec::new();
    for (feed, (_, pcm)) in audio.iter().enumerate() {
        for run in runs_of(pcm) {
            let begins = run.at as i64 - run.from as i64;
            match heard.last_mut() {
                Some(s) if (s.feed, s.code, s.begins) == (feed, run.code, begins) => {
                    s.to = run.from + run.len;
                }
                _ => heard.push(Stretch {
                    feed,
                    code: run.code,
                    begins,
                    from: run.from,
                    to: run.from + run.len,
                }),
            }
        }
    }
    (heard, audio.iter().map(|(_, pcm)| pcm.len() / 2).collect())
}

/// A section of a song is repeated, and given up; playback is to stop after the song;
/// songs are mixed or not, repeated or not, the radio is on or not, the sleep timer
/// pauses and "play" goes on, all in any order and at any time of the first song. Whatever of that is set, the song is heard to its end,
/// the section from its beginning to its end every time, nothing of another song before,
/// and then comes what has to come: the next song (mixed with it or not), the song
/// again, or silence with the next one ready.
#[test]
fn a_song_ends_as_was_asked_whatever_else_is_set() {
    most_seeds_tell_something(8, ends_as_asked);
}

/// (Whether it tells anything: on a busy machine something may be told too late.)
fn ends_as_asked(seed: u64) -> bool {
    let world = World::get();
    let mut rng = fastrand::Rng::with_seed(seed.wrapping_mul(0x51_7C_C1) ^ 0xA_B);
    let first: TrackId = [9, 10][rng.usize(..2)];
    let mut others: Vec<TrackId> = vec![5, 6, 7, 8];
    rng.shuffle(&mut others);
    let queue = [first, others[0], others[1]];
    let song = world.coded(first).expect("coded");
    let crossfade = [0, 0, 1, 3][rng.usize(..4)];
    let repeat = [RepeatMode::Off, RepeatMode::One, RepeatMode::All][rng.usize(..3)];
    let (stop, section, radio) = (rng.bool(), rng.bool(), rng.bool());
    let naps = rng.usize(..3) == 0;
    let mut host = world.host();
    host.radio_pool = vec![3, 4];
    let lengths: HashMap<TrackId, u64> = host
        .tracks
        .iter()
        .map(|(id, t)| (*id, t.duration_ms))
        .collect();
    let config = PlayerConfig {
        default_volume: 1.0,
        crossfade_secs: crossfade,
        ..Default::default()
    };
    let rig = Rig::start_from(host, config, |_| {});
    // (Some two and a half times as fast as a clock: between the end of a section and
    // the end of its song there are 300 ms.)
    rig.pace_ms.store(5, Ordering::Relaxed);
    let mut said = vec![format!(
        "{queue:?} crossfade {crossfade} {repeat:?} stop {stop} section {section} \
         radio {radio} sleeps {naps}"
    )];
    rig.send(play(&queue, 0));
    // How far the first song goes before the next is mixed into it (which begins the
    // next song: marks are for the one that is current).
    let mixed = |one: TrackId, other: TrackId| -> i64 {
        let fade = (u64::from(crossfade) * 1000)
            .min(lengths[&one] / 2)
            .min(lengths[&other] / 2);
        if fade < 500 {
            0
        } else {
            fade as i64 * i64::from(RATE) / 1000
        }
    };
    let last = lengths[&first] - mixed(first, queue[1]) as u64 * 1000 / u64::from(RATE);
    // What is set, and at which place of the first song.
    let mut plan: Vec<(u64, &str)> = Vec::new();
    let early = |rng: &mut fastrand::Rng| rng.u64(..last - 350);
    if repeat != RepeatMode::Off {
        plan.push((early(&mut rng), "repeat"));
    }
    if stop {
        plan.push((early(&mut rng), "stop"));
    }
    if radio {
        plan.push((early(&mut rng), "radio"));
    }
    if section {
        // (Close to where the next song is mixed in, too; at the end of a song that is
        // not mixed there is no room for a section.)
        let room = if mixed(first, queue[1]) > 0 { 350 } else { 900 };
        let a = rng.u64(..last - room);
        plan.push((a, "mark"));
        plan.push((rng.u64(a + 20..last - 250), "mark"));
    }
    if naps {
        plan.push((rng.u64(30..last - 800), "sleep"));
    }
    plan.sort();
    let mut marked = None;
    let place = Duration::from_secs(20);
    // The sleep timer runs out in a moment, and is followed by "play" (which goes on
    // where it was, as loud as it was: see what is heard at the end).
    let sleep = |after: u64, said: &[String]| {
        rig.send(Command::SetSleepTimer(Some(Duration::from_millis(after))));
        let s = wait_for(&rig, place, |s| s.state == PlayState::Paused)
            .unwrap_or_else(|s| panic!("does not sleep: {s:?}\n  {}", said.join("\n  ")));
        assert_eq!((s.sleep_at, s.volume), (None, 1.0));
        std::thread::sleep(Duration::from_millis(20));
        let quiet = rig.output.position();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(rig.output.position(), quiet, "{}", said.join("\n  "));
        rig.send(Command::Play);
        wait_for(&rig, place, |s| s.state == PlayState::Playing).expect("plays on");
        s
    };
    // (On a busy machine the song may be over before it is told: then there is nothing
    // to be said about this seed. A song that is repeated begins again.)
    let over = |s: &PlayerSnapshot, seen: u64| {
        Rig::track(s).is_some_and(|track| track != first) || s.position_ms < seen
    };
    let mut seen = 0;
    for (at, what) in plan {
        let reached = wait_asking(&rig, place, |s| {
            // (Behind a section it does not come.)
            let in_section = s.section.is_some_and(|m| m.to_ms.is_some());
            in_section || over(s, seen) || (s.state == PlayState::Playing && s.position_ms >= at)
        });
        let s =
            reached.unwrap_or_else(|s| panic!("{at} not reached: {s:?}\n  {}", said.join("\n  ")));
        said.push(format!("{what} at {} for {at}", s.position_ms));
        if marked.is_none_or(|m: SectionRepeat| m.to_ms.is_none()) {
            if over(&s, seen) || s.position_ms + 200 > last {
                return false;
            }
            seen = s.position_ms;
        }
        if what == "sleep" {
            let slept = sleep(rng.u64(..60), &said);
            if Rig::track(&slept) != Some(first) || slept.position_ms + 200 > last {
                return false;
            }
            said.push(format!("slept at {}", slept.position_ms));
            assert_eq!(slept.section, marked, "{}", said.join("\n  "));
            continue;
        }
        rig.send(match what {
            "repeat" => Command::SetRepeat(repeat),
            "stop" => Command::SetStopAfterCurrent(true),
            "radio" => Command::SetRadio(true),
            _ => Command::MarkSection,
        });
        if what == "mark" {
            let before = marked.is_some();
            let s = wait_for(&rig, place, |s| {
                over(s, seen) || s.section.is_some_and(|m| m.to_ms.is_some() == before)
            })
            .unwrap_or_else(|s| panic!("not marked: {s:?}\n  {}", said.join("\n  ")));
            if s.section.is_none() {
                return false;
            }
            marked = s.section;
        }
    }
    if let Some(marked) = marked {
        said.push(format!("{marked:?}"));
        // Some rounds of it.
        let feeds = rig.audio.lock().expect("lock").len();
        let rounds = rng.usize(1..4);
        let deadline = Instant::now() + place;
        while rig.audio.lock().expect("lock").len() < feeds + rounds {
            assert!(
                Instant::now() < deadline,
                "no round\n  {}",
                said.join("\n  ")
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(rng.u64(..200)));
        if naps && rng.bool() {
            let slept = sleep(rng.u64(..60), &said);
            said.push(format!("slept in the section at {}", slept.position_ms));
            assert_eq!(
                (Rig::track(&slept), slept.section),
                (Some(first), Some(marked)),
                "{}",
                said.join("\n  ")
            );
        }
        rig.send(if rng.bool() {
            Command::ClearSection
        } else {
            Command::MarkSection
        });
        wait_for(&rig, place, |s| s.section.is_none()).expect("given up");
    }
    // The song after which something is to happen: over.
    let follows = if repeat == RepeatMode::One {
        first
    } else {
        queue[1]
    };
    if stop {
        let s = wait_for(&rig, place, |s| s.state == PlayState::Paused)
            .unwrap_or_else(|s| panic!("does not stop: {s:?}\n  {}", said.join("\n  ")));
        said.push(format!(
            "stopped: {:?} {} {}",
            Rig::track(&s),
            s.position_ms,
            s.stop_after_current
        ));
        assert_eq!(
            (Rig::track(&s), s.position_ms),
            (Some(follows), 0),
            "{}",
            said.join("\n  ")
        );
        assert!(!s.stop_after_current && s.sleep_at.is_none());
        rig.send(Command::Play);
    }
    if repeat == RepeatMode::One {
        // (Its second round: the place goes back.)
        let furthest = AtomicU64::new(0);
        let again = wait_asking(&rig, place, |s| {
            stop || s.position_ms < furthest.fetch_max(s.position_ms, Ordering::Relaxed)
        });
        assert!(again.is_ok(), "not again\n  {}", said.join("\n  "));
    } else {
        let on = wait_for(&rig, place, |s| Rig::track(s) == Some(queue[1]));
        assert!(on.is_ok(), "{on:?}\n  {}", said.join("\n  "));
    }
    rig.send(Command::SetRepeat(RepeatMode::Off));
    rig.send(Command::SetRadio(false));
    let over = wait_for(&rig, Duration::from_secs(40), |s| {
        s.state == PlayState::Ended
    });
    let over = over.unwrap_or_else(|s| panic!("{s:?}\n  {}", said.join("\n  ")));

    let (heard, feeds) = stretches(&rig);
    let story = || format!("{heard:#?}\n{feeds:?}\n  {}", said.join("\n  "));
    // The first song: as often as its section was gone through, then to its end. (The
    // place at which a feed begins is told by how its frames lie: its first ones are
    // faded in.)
    let mut heard_now = heard.iter().copied().peekable();
    let mut before = heard_now.next().expect("something");
    assert_eq!(
        (before.code, before.from, before.begins),
        (song.code, 0, 0),
        "{}",
        story()
    );
    let frames = |ms: u64| ms as i64 * i64::from(RATE) / 1000;
    while let Some(round) = heard_now.next_if(|s| {
        // (Not the song again, which begins at its beginning.)
        s.code == song.code && s.feed != before.feed && s.begins < 0
    }) {
        assert_eq!(
            before.feed + 1,
            round.feed,
            "something in between\n{}",
            story()
        );
        let left_at = feeds[before.feed] as i64 - before.begins;
        // (What is faded out by the sleep timer is not seen as it is.)
        let heard_to = if naps { left_at } else { before.to as i64 };
        let goes_back = marked.is_some_and(|marked| {
            (-round.begins - frames(marked.from_ms)).abs() <= 45
                && heard_to >= frames(marked.to_ms.expect("marked")) - 45
        });
        // What follows was decided anew when the next song was mixed in already: the
        // song goes on where it was in a new feed.
        let goes_on = (left_at - 265 - 512 - 45..=left_at + 45).contains(&-round.begins);
        assert!(
            goes_back || goes_on,
            "{before:?}, then {round:?}\n{}",
            story()
        );
        before = round;
    }
    // Then each of what follows (with what the radio had added to it).
    let queue: Vec<TrackId> = over.queue.iter().map(|item| item.track).collect();
    let mut rest = vec![first, follows];
    rest.extend(if repeat == RepeatMode::One {
        &queue[1..]
    } else {
        &queue[2..]
    });
    let mut was = before;
    for (n, pair) in rest.windows(2).enumerate() {
        let [last, next] = [pair[0], pair[1]].map(|id| world.coded(id).expect("coded"));
        let ends = was.begins + last.len() as i64;
        if n == 0 && stop {
            assert_eq!(
                (was.to, feeds[was.feed] as i64),
                (last.len(), ends),
                "whole\n{}",
                story()
            );
            was = heard_now
                .next()
                .unwrap_or_else(|| panic!("no {pair:?}\n{}", story()));
            assert_eq!(
                (was.code, was.begins, was.from),
                (next.code, 0, 0),
                "{}",
                story()
            );
            continue;
        }
        let album = pair == [5, 6] || pair == [6, 5] || pair[0] == pair[1];
        let mix = if album { 0 } else { mixed(pair[0], pair[1]) };
        let mixed_out = rest.get(n + 2).map_or(0, |then| {
            let album = [pair[1], *then] == [5, 6] || [pair[1], *then] == [6, 5];
            if album { 0 } else { mixed(pair[1], *then) }
        });
        assert!(was.to as i64 >= last.len() as i64 - mix - 45, "{}", story());
        // (A section given up when the song was decoded beyond where the next is mixed
        // in already: it is mixed in from there on, for not quite as long.)
        let later = match heard_now.peek() {
            Some(now) if n == 0 && marked.is_some() && now.code == next.code => {
                (now.begins - (ends - mix)).clamp(0, mix)
            }
            _ => 0,
        };
        let begins = ends - mix + later;
        let mix = mix - later;
        if mix + mixed_out + 45 >= next.len() as i64 {
            // (Mixed from its beginning to its end: nothing is heard of it as it is.)
            was = Stretch {
                feed: was.feed,
                code: next.code,
                begins,
                from: 0,
                to: next.len(),
            };
        } else {
            let now = heard_now
                .next()
                .unwrap_or_else(|| panic!("no {pair:?}\n{}", story()));
            assert_eq!(
                (now.feed, now.code, now.begins),
                (was.feed, next.code, begins),
                "mixed for {mix}\n{}",
                story()
            );
            assert!(now.from as i64 <= mix + 45, "{}", story());
            was = now;
        }
    }
    assert_eq!(heard_now.next(), None, "{}", story());
    let end = world.coded(rest[rest.len() - 1]).expect("coded").len() as i64;
    assert_eq!(
        feeds[was.feed] as i64,
        was.begins + end,
        "to its end\n{}",
        story()
    );
    true
}

// ----- places in songs ------------------------------------------------------------------

/// Where a feed has to begin: the queue place of the song, and the frame of it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Goal {
    song: usize,
    frame: i64,
}

/// Seeks to anywhere (near the end, beyond it, while two songs are mixed, while the last
/// seek is not heard yet), other songs chosen, pauses, a sleep timer that runs out or is
/// taken back, all at random moments of a few songs that go round. Every feed begins
/// where it was asked to, and within a feed each song is followed by the next one,
/// joined or mixed as it should be, without a frame left out or heard twice.
#[test]
fn wherever_a_song_is_sent_it_goes_on_from_there_as_it_should() {
    for_each_seed(8, goes_anywhere);
}

fn goes_anywhere(seed: u64) {
    let world = World::get();
    let mut rng = fastrand::Rng::with_seed(seed.wrapping_mul(0x71_3D_05) ^ 0x33);
    let mut queue: Vec<TrackId> = vec![7, 8, 9, 10];
    rng.shuffle(&mut queue);
    queue.truncate(3);
    // (Two songs of one album, which are never mixed.)
    queue.splice(1..1, [5, 6]);
    let songs: Vec<Coded> = queue
        .iter()
        .map(|id| world.coded(*id).expect("coded"))
        .collect();
    let crossfade = [0, 1, 2, 5][rng.usize(..4)];
    let host = world.host();
    let lengths: Vec<u64> = queue.iter().map(|id| host.tracks[id].duration_ms).collect();
    let mix = |n: usize| -> i64 {
        let next = (n + 1) % queue.len();
        let fade = (u64::from(crossfade) * 1000)
            .min(lengths[n] / 2)
            .min(lengths[next] / 2);
        if fade < 500 || (queue[n], queue[next]) == (5, 6) {
            0
        } else {
            fade as i64 * i64::from(RATE) / 1000
        }
    };
    let config = PlayerConfig {
        default_volume: 1.0,
        crossfade_secs: crossfade,
        ..Default::default()
    };
    let rig = Rig::start_from(host, config, |_| {});
    let mut said = vec![format!("{queue:?} crossfade {crossfade}")];
    rig.send(play(&queue, 0));
    rig.send(Command::SetRepeat(RepeatMode::All));
    let place = Duration::from_secs(20);
    let now = |said: &[String]| {
        wait_asking(&rig, place, |_| true)
            .unwrap_or_else(|s| panic!("no answer: {s:?}\n  {}", said.join("\n  ")))
    };
    // What each feed that was heard had to begin with, as far as that is known.
    let mut goals: HashMap<u16, Goal> = HashMap::new();
    let mut goal = Some(Goal { song: 0, frame: 0 });
    for _ in 0..rng.usize(8..30) {
        if rng.u8(..3) > 0 {
            // (Until it is heard: then the feed is the one that was asked for.)
            let heard = wait_asking(&rig, place, |s| s.state == PlayState::Playing);
            assert!(heard.is_ok(), "{heard:?}\n  {}", said.join("\n  "));
            if let Some(goal) = goal.take() {
                goals.insert(rig.output.position().0, goal);
            }
            std::thread::sleep(Duration::from_millis(rng.u64(..250)));
        }
        let before = now(&said);
        let song = before.queue_index.expect("a song");
        let len = lengths[song];
        let (command, to) = match rng.usize(..10) {
            0..=2 => {
                let ms = rng.u64(..len);
                (Command::SeekTo(ms), Some((song, ms)))
            }
            3 | 4 => {
                let ms = len - 30 + rng.u64(..30);
                (Command::SeekTo(ms), Some((song, ms)))
            }
            5 => (Command::SeekTo(len + rng.u64(..5_000)), Some((song, len))),
            6 => {
                let to = rng.usize(..queue.len());
                (Command::JumpTo(before.queue[to].id), Some((to, 0)))
            }
            7 => (Command::Next, Some(((song + 1) % queue.len(), 0))),
            8 => (Command::Pause, None),
            _ => (
                Command::SetSleepTimer(Some(Duration::from_millis(rng.u64(..300)))),
                None,
            ),
        };
        said.push(format!(
            "{:?} {song} {}: {command:?}",
            before.state, before.position_ms
        ));
        let sleeps = matches!(command, Command::SetSleepTimer(_));
        rig.send(command);
        if let Some((song, ms)) = to {
            let after = now(&said);
            // (A song may have ended between the two: then it is not known which one
            // was sent there, and near its end it may be over by now.)
            let there = after.queue_index == Some(song);
            goal = there.then_some(Goal {
                song,
                frame: (ms * u64::from(RATE) / 1000) as i64,
            });
            continue;
        }
        if sleeps && rng.bool() {
            // Taken back, somewhere in its fade: as loud as before.
            std::thread::sleep(Duration::from_millis(rng.u64(..200)));
            rig.send(Command::SetSleepTimer(None));
        } else {
            let paused = wait_asking(&rig, place, |s| s.state == PlayState::Paused);
            let s = paused.unwrap_or_else(|s| panic!("plays on: {s:?}\n  {}", said.join("\n  ")));
            assert!(s.sleep_at.is_none() && s.volume == 1.0, "{s:?}");
            std::thread::sleep(Duration::from_millis(rng.u64(..60)));
        }
        // (A song that was sent somewhere before it was paused may have been stopped
        // before its feed was heard: the next feed begins there as well.)
        rig.send(Command::Play);
    }
    rig.send(Command::SetSleepTimer(None));
    rig.send(Command::Play);
    let heard = wait_asking(&rig, place, |s| s.state == PlayState::Playing);
    assert!(heard.is_ok(), "{heard:?}\n  {}", said.join("\n  "));
    std::thread::sleep(Duration::from_millis(300));
    let last = rig.player.snapshot();
    rig.send(Command::Stop);
    now(&said);

    let epochs: Vec<u16> = rig
        .audio
        .lock()
        .expect("lock")
        .iter()
        .map(|(e, _)| *e)
        .collect();
    let (heard, feeds) = stretches(&rig);
    let ran_dry = rig.ran_dry();
    let story = || {
        format!(
            "{heard:?}\n{epochs:?} {feeds:?}\n{goals:?}\ndry {ran_dry}\n  {}",
            said.join("\n  ")
        )
    };
    let of = |code: u16| {
        songs
            .iter()
            .position(|song| song.code == code)
            .expect("in the queue")
    };
    // Where in a feed a song begins, when the song `one` began at `begins` (before the
    // feed, if it was not begun at its beginning): every song between them has its place
    // too, also one of which nothing was heard as it is (mixed from its beginning to
    // its end, or while the sleep timer turned the sound down).
    let begins_at = |one: usize, begins: i64, other: usize| -> (i64, i64) {
        let ends = begins + songs[one].len() as i64;
        // (Where the feed began behind the place from which the next is mixed in, there
        // is less left than that.)
        let mut at = if -begins <= songs[one].len() as i64 - mix(one) {
            (ends - mix(one), ends - mix(one))
        } else {
            (0, ends)
        };
        let mut song = (one + 1) % songs.len();
        while song != other {
            let step = songs[song].len() as i64 - mix(song);
            at = (at.0 + step, at.1 + step);
            song = (song + 1) % songs.len();
        }
        at
    };
    let within = |(from, to): (i64, i64), at: i64| (from - 45..=to + 45).contains(&at);
    let mut looked_at = 0;
    for (feed, epoch) in epochs.iter().enumerate() {
        let of_feed: Vec<&Stretch> = heard.iter().filter(|s| s.feed == feed).collect();
        if let (Some(goal), Some(first)) = (goals.get(epoch), of_feed.first()) {
            let song = of(first.code);
            let there = song == goal.song && within((-goal.frame, -goal.frame), first.begins);
            assert!(
                there || within(begins_at(goal.song, -goal.frame, song), first.begins),
                "feed {epoch} begins with {first:?}, not at {goal:?}\n{}",
                story()
            );
            looked_at += 1;
        }
        for pair in of_feed.windows(2) {
            let (one, other) = (of(pair[0].code), of(pair[1].code));
            let right = begins_at(one, pair[0].begins, other);
            assert!(
                within(right, pair[1].begins),
                "feed {epoch}: {pair:?}, not at {right:?}\n{}",
                story()
            );
        }
    }
    assert!(looked_at > 0, "nothing was looked at\n{}", story());
    assert!(last.queue_index.is_some());
}

/// Another speed, a room correction, virtual speakers, another output setting, for a
/// moment each and one after the other while a song plays: the song goes on where it is,
/// at each change and back again, by as much as was heard at that speed.
#[test]
fn a_song_goes_on_where_it_is_whatever_its_sound_becomes() {
    for_each_seed(8, sounds_come_and_go);
}

fn sounds_come_and_go(seed: u64) {
    let world = World::get();
    let mut rng = fastrand::Rng::with_seed(seed.wrapping_mul(0x9D_2C_57) ^ 0x44);
    let config = PlayerConfig {
        default_volume: 1.0,
        ..Default::default()
    };
    let rig = Rig::start_from(world.host(), config, |_| {});
    rig.pace_ms.store(4, Ordering::Relaxed);
    let place = Duration::from_secs(20);
    let mut said = Vec::new();
    rig.send(play(&[10], 0));
    /// What was changed: where the output was (feed and frames) before and after the
    /// player took each of the two commands, and the speed in between.
    struct Round {
        on: [(u16, u64); 2],
        off: [(u16, u64); 2],
        after: u16,
        speed: u64,
        late: u64,
    }
    let mut rounds: Vec<Round> = Vec::new();
    let until_heard = |old: u16, said: &[String]| -> Option<u16> {
        let heard = wait_asking(&rig, place, |s| {
            s.state == PlayState::Ended
                || (s.state == PlayState::Playing && rig.output.position().0 != old)
        });
        let s = heard.unwrap_or_else(|s| panic!("{s:?}\n  {}", said.join("\n  ")));
        (s.state == PlayState::Playing).then(|| rig.output.position().0)
    };
    let tell = |command: Command| -> [(u16, u64); 2] {
        let before = rig.output.position();
        rig.send(command);
        let answer = wait_asking(&rig, place, |_| true);
        assert!(answer.is_ok(), "{answer:?}");
        [before, rig.output.position()]
    };
    let mut feed = until_heard(0, &said).expect("it plays");
    loop {
        std::thread::sleep(Duration::from_millis(rng.u64(20..90)));
        // (A response whose peak lies late lets the song out that much later: until then
        // it does not go on, see `Convolver::delay_frames`.)
        let mut late = 0;
        let (on, off, speed) = match rng.usize(..5) {
            0 | 1 => {
                let speed = [50, 75, 90, 125, 150, 200][rng.usize(..6)];
                (
                    Command::SetSpeed(speed),
                    Command::SetSpeed(100),
                    u64::from(speed),
                )
            }
            2 => {
                let is_late = rng.bool();
                late = if is_late { u64::from(RATE) / 3 } else { 0 };
                (
                    Command::SetRoom(Some(impulse(is_late))),
                    Command::SetRoom(None),
                    100,
                )
            }
            3 => (Command::SetSpatial(true), Command::SetSpatial(false), 100),
            _ => {
                let output = OutputSettings {
                    exclusive: true,
                    ..Default::default()
                };
                (
                    Command::SetOutput(output),
                    Command::SetOutput(OutputSettings::default()),
                    100,
                )
            }
        };
        said.push(
            format!("{:?}: {on:?}", rig.output.position())
                .chars()
                .take(90)
                .collect(),
        );
        let on = tell(on);
        let Some(with) = until_heard(feed, &said) else {
            break;
        };
        // (At another speed for longer: one that is a little off shows only then.)
        let stay = if speed == 100 { 0..150 } else { 100..400 };
        std::thread::sleep(Duration::from_millis(rng.u64(stay)));
        let off = tell(off);
        let Some(after) = until_heard(with, &said) else {
            break;
        };
        if on[0].0 == feed && off[0].0 == with {
            rounds.push(Round {
                on,
                off,
                after,
                speed,
                late,
            });
        }
        feed = after;
    }
    let audio = rig.audio.lock().expect("lock").clone();
    let epochs: Vec<u16> = audio.iter().map(|(epoch, _)| *epoch).collect();
    let (heard, feeds) = stretches(&rig);
    let start = |epoch: u16| {
        let feed = epochs.iter().position(|e| *e == epoch)?;
        let first = heard.iter().find(|s| s.feed == feed)?;
        Some(-first.begins)
    };
    let mut looked_at = 0;
    for Round {
        on,
        off,
        after,
        speed,
        late,
    } in &rounds
    {
        let story = || {
            format!(
                "{on:?} {off:?} {after} at {speed} %\n{heard:?}\n{epochs:?} {feeds:?}\n  {}",
                said.join("\n  ")
            )
        };
        let (Some(from), Some(to)) = (start(on[0].0), start(*after)) else {
            continue;
        };
        // How far a feed had got when the player took a command, at the least and at the
        // most. (Later than that answer the feed after it may have begun: then the one
        // before it had got as far as it ever did.)
        let got = |told: &[(u16, u64); 2], speed: u64, late: u64| -> (i64, i64) {
            let feed = told[0].0;
            let most = if told[1].0 == feed {
                told[1].1
            } else {
                let at = epochs.iter().position(|e| *e == feed).expect("heard");
                feeds[at] as u64
            };
            let song = |frames: u64| (frames.saturating_sub(late) * speed / 100) as i64;
            (song(told[0].1), song(most))
        };
        let (first, second) = (got(on, 100, 0), got(off, *speed, *late));
        // (A block is under way, and places are told in milliseconds.)
        let least = from + first.0 + second.0 - 4 * 45;
        let most = from + first.1 + second.1 + 2 * 512 + 4 * 45;
        assert!(
            (least..=most).contains(&to),
            "goes on at {to}, not between {least} and {most}: {}",
            story()
        );
        looked_at += 1;
    }
    assert!(looked_at > 0 || rounds.len() < 2, "nothing was looked at");
}

/// A section is repeated at another speed (set before it is marked or while it is), the
/// next song mixed in or not: every round of it is as long as the section is at that
/// speed. Back at the speed of the song, it goes round from mark to mark.
#[test]
fn a_section_is_as_long_as_it_was_marked_at_any_speed() {
    most_seeds_tell_something(8, |seed| {
        let mut rng = fastrand::Rng::with_seed(seed.wrapping_mul(0x2F_6E_2B) ^ 0x5EC);
        let config = PlayerConfig {
            default_volume: 1.0,
            crossfade_secs: [0, 3][rng.usize(..2)],
            ..Default::default()
        };
        let rig = Rig::start_from(World::get().host(), config, |_| {});
        let speed = [50, 75, 90, 125, 150, 200][rng.usize(..6)];
        rig.pace_ms
            .store(if speed > 100 { 8 } else { 4 }, Ordering::Relaxed);
        let place = Duration::from_secs(20);
        rig.send(play(&[10, 8], 0));
        let before = rng.bool();
        if before {
            rig.send(Command::SetSpeed(speed));
        }
        let from = rng.u64(..1_500);
        for at in [from, from + rng.u64(100..1_000)] {
            wait_asking(&rig, place, |s| {
                s.state == PlayState::Playing && s.position_ms >= at
            })
            .expect("there");
            rig.send(Command::MarkSection);
        }
        let marked = wait_for(&rig, place, |s| {
            s.section.is_some_and(|m| m.to_ms.is_some())
        })
        .expect("marked");
        if !before {
            rig.send(Command::SetSpeed(speed));
        }
        // Heard at that speed, and marked: from the next feed on, each is a round.
        let feeds = || rig.audio.lock().expect("lock").len();
        let more = |rounds: usize| {
            let until = feeds() + rounds;
            let deadline = Instant::now() + place;
            while feeds() < until {
                assert!(Instant::now() < deadline, "no round: {marked:?} {speed}");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let s = wait_asking(&rig, place, |s| s.state == PlayState::Playing).expect("plays");
        assert_eq!((Rig::track(&s), s.section), (Some(10), marked.section));
        let first = feeds();
        more(rng.usize(2..5));
        let last = feeds() - 1;
        std::thread::sleep(Duration::from_millis(rng.u64(..100)));
        rig.send(Command::SetSpeed(100));
        let s = wait_asking(&rig, place, |s| s.state == PlayState::Playing).expect("plays");
        assert_eq!((Rig::track(&s), s.section), (Some(10), marked.section));
        let as_it_is = feeds();
        more(3);
        let s = wait_asking(&rig, place, |_| true).expect("an answer");
        assert_eq!((Rig::track(&s), s.section), (Some(10), marked.section));

        let (heard, lengths) = stretches(&rig);
        let section = marked.section.expect("marked");
        let (from, to) = (section.from_ms, section.to_ms.expect("its end"));
        let song = |frames: i64| frames * 10 / 441;
        let story = || format!("{section:?} at {speed} %, {first}..{last}: {lengths:?}\n{heard:?}");
        let rounds: Vec<i64> = (first..last)
            .map(|feed| song(lengths[feed] as i64 * i64::from(speed) / 100))
            .collect();
        let long = (to - from) as i64;
        assert!(
            rounds.iter().all(|r| *r >= long - 3),
            "{rounds:?} {}",
            story()
        );
        // (Looked at every 20 ms, and the next round has to be opened: on a busy machine
        // that takes longer, and not in every round.)
        let least = *rounds.iter().min().expect("rounds");
        let as_marked = heard
            .iter()
            .filter(|s| (as_it_is..as_it_is + 2).contains(&s.feed));
        for round in as_marked {
            assert_eq!(round.code, 10, "{}", story());
            assert!(
                (song(-round.begins) - from as i64).abs() <= 1,
                "{}",
                story()
            );
            assert!(song(round.to as i64) >= to as i64 - 1, "{}", story());
        }
        least <= long + 250
    });
}

/// Two marks close together, shortly before the next song is mixed in: the section is
/// made half a second long, which is beyond where the mix begins, and that was decoded
/// already. It is the section that is played then, and not the next song.
#[test]
fn a_section_marked_right_before_a_crossfade_is_repeated() {
    let config = PlayerConfig {
        default_volume: 1.0,
        crossfade_secs: 3,
        ..Default::default()
    };
    let rig = Rig::start_from(World::get().host(), config, |_| {});
    rig.pace_ms.store(8, Ordering::Relaxed);
    // (The second song is mixed in one second before the end of the first.)
    rig.send(play(&[9, 8], 0));
    let place = Duration::from_secs(20);
    wait_asking(&rig, place, |s| s.position_ms >= 1_700).expect("nearly there");
    rig.send(Command::MarkSection);
    rig.send(Command::MarkSection);
    let marked = wait_for(&rig, place, |s| s.section.is_some()).expect("marked");
    let section = marked.section.expect("marked");
    let (from, to) = (section.from_ms, section.to_ms.expect("its end"));
    assert_eq!(to, from + 500, "as short as a section may be");
    assert!((1_700..1_950).contains(&from), "marked in time: {from}");
    // Three rounds of it.
    let furthest = AtomicU64::new(0);
    for round in 0..3 {
        furthest.store(0, Ordering::Relaxed);
        let back = wait_asking(&rig, place, |s| {
            assert_eq!(Rig::track(s), Some(9), "the next song in round {round}");
            assert_eq!(s.section, Some(section));
            s.position_ms < furthest.fetch_max(s.position_ms, Ordering::Relaxed)
        });
        assert!(back.is_ok(), "does not go back");
    }
    // Nothing of the next song was heard, also not mixed into this one.
    let (heard, _) = stretches(&rig);
    assert!(heard.iter().all(|s| s.code == 9), "{heard:?}");
    let last_whole = heard[1..].iter().map(|s| s.to).max().expect("rounds");
    assert!(
        last_whole >= to as usize * 441 / 10 - 45,
        "to its end: {heard:?}"
    );
}
