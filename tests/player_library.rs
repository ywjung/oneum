//! The player and the library together: a player with an offline engine whose host is the
//! one of the app, with a real library in a temporary folder behind it. What the player
//! says (what was played, for how long, where long songs were left off, the session) is
//! in the database in the end, whatever became of the database meanwhile, and the next
//! start goes on with it.

#[path = "library_support.rs"]
mod library_support;
mod player_support;

use library_support::TestEnv;
use oneum::app::host::LibraryHost;
use oneum::audio::ReplayGainSettings;
use oneum::library::Library;
use oneum::model::TrackId;
use oneum::playback::{
    Command, PlayState, PlayableTrack, PlayerConfig, PlayerHost, PlayerSnapshot, RepeatMode,
    Session,
};
use player_support::{Rig, play};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What the player said of the songs, in its order.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Said {
    Play(TrackId),
    Listened(TrackId, u64),
    Place(TrackId, Option<u64>),
}

/// The host of the app, and a record of what it was told.
struct Watched {
    host: LibraryHost,
    said: Mutex<Vec<Said>>,
    saved: Mutex<Option<Session>>,
}

impl Watched {
    fn new(library: &Arc<Library>) -> Arc<Watched> {
        Arc::new(Watched {
            host: LibraryHost::new(library.clone(), || {}),
            said: Mutex::default(),
            saved: Mutex::default(),
        })
    }
    fn say(&self, what: Said) {
        self.said.lock().expect("lock").push(what);
    }
}

impl PlayerHost for Watched {
    fn track(&self, id: TrackId) -> Option<PlayableTrack> {
        self.host.track(id)
    }
    fn has_track(&self, id: TrackId) -> bool {
        self.host.has_track(id)
    }
    fn merged_into(&self, id: TrackId) -> Option<TrackId> {
        self.host.merged_into(id)
    }
    fn album_of(&self, id: TrackId) -> Option<u64> {
        self.host.album_of(id)
    }
    fn rating_of(&self, id: TrackId) -> u8 {
        self.host.rating_of(id)
    }
    fn radio_picks(&self, seed: TrackId, exclude: &[TrackId], count: usize) -> Vec<TrackId> {
        self.host.radio_picks(seed, exclude, count)
    }
    fn resume_point(&self, id: TrackId) -> Option<u64> {
        self.host.resume_point(id)
    }
    fn load_session(&self) -> Option<Session> {
        self.host.load_session()
    }
    fn changed(&self) {}
    fn record_play(&self, id: TrackId) {
        self.say(Said::Play(id));
        self.host.record_play(id);
    }
    fn record_listened(&self, id: TrackId, listened_ms: u64) {
        self.say(Said::Listened(id, listened_ms));
        self.host.record_listened(id, listened_ms);
    }
    fn set_resume_point(&self, id: TrackId, position_ms: Option<u64>) {
        self.say(Said::Place(id, position_ms));
        self.host.set_resume_point(id, position_ms);
    }
    fn save_session(&self, session: &Session, queue_changed: bool) -> bool {
        let saved = self.host.save_session(session, queue_changed);
        assert!(saved, "the host takes every session");
        *self.saved.lock().expect("lock") = Some(session.clone());
        saved
    }
}

/// A mono WAV of `rate` Hz with a sound of its own (`n`) and a title.
fn write_song(path: &Path, n: usize, rate: u32, frames: usize) {
    let mut rng = fastrand::Rng::with_seed(n as u64);
    let data = frames as u32 * 2;
    let mut bytes = Vec::with_capacity(44 + data as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&[1, 0, 1, 0]);
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&(rate * 2).to_le_bytes());
    bytes.extend_from_slice(&[2, 0, 16, 0]);
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data.to_le_bytes());
    for _ in 0..frames {
        bytes.extend_from_slice(&rng.i16(-9_000..9_000).to_le_bytes());
    }
    std::fs::write(path, bytes).expect("write wav");
}

/// Short songs, and one long enough to be gone on with where it was left off.
fn library_of_songs(env: &TestEnv) -> (Arc<Library>, Vec<TrackId>, TrackId) {
    let lengths = [4_410, 13_230, 22_050, 30_870, 44_100, 66_150, 8_820, 17_640];
    let mut files: Vec<_> = lengths
        .iter()
        .enumerate()
        .map(|(n, frames)| {
            let path = env.music().join(format!("{n}.wav"));
            write_song(&path, n, 44_100, *frames);
            path
        })
        .collect();
    let long = env.music().join("long.wav");
    write_song(&long, 99, 2_000, 2_000 * 21 * 60);
    files.push(long);
    let library = env.open();
    let mut ids = library.import_files(&files);
    assert_eq!(ids.len(), files.len());
    let long = ids.pop().expect("the long one");
    (library, ids, long)
}

/// Another program at the database: it holds it for a while, or it cannot be written for
/// a while (a full disk), until it is told to end. At the end nothing stands in the way,
/// except that it may be held for a moment longer.
fn disturb(db: &Path, seed: u64, end: &AtomicBool) {
    const TABLES: [&str; 4] = ["history", "resume_points", "queue", "kv"];
    let mut rng = fastrand::Rng::with_seed(seed ^ 0xD15C);
    let db = rusqlite::Connection::open(db).expect("db");
    db.busy_timeout(Duration::from_secs(20)).expect("timeout");
    let nap = |ms: u64| {
        let until = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < until && !end.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    while !end.load(Ordering::Relaxed) {
        nap(rng.u64(5..300));
        if rng.bool() {
            db.execute_batch("BEGIN IMMEDIATE").expect("held");
            // (Now and then for longer than a writer waits: five seconds.)
            nap(if rng.u8(..40) == 0 {
                5_500
            } else {
                rng.u64(5..500)
            });
            db.execute_batch("COMMIT").expect("let go");
        } else {
            let table = TABLES[rng.usize(..4)];
            for what in ["INSERT", "UPDATE"] {
                db.execute_batch(&format!(
                    "CREATE TRIGGER no_{what} BEFORE {what} ON {table} \
                     BEGIN SELECT RAISE(ABORT, 'injected failure'); END;"
                ))
                .expect("trigger");
            }
            nap(rng.u64(50..1_500));
            db.execute_batch("DROP TRIGGER no_INSERT; DROP TRIGGER no_UPDATE;")
                .expect("dropped");
        }
    }
    if rng.bool() {
        db.execute_batch("BEGIN IMMEDIATE").expect("held");
        std::thread::sleep(Duration::from_millis(rng.u64(100..1_500)));
        db.execute_batch("COMMIT").expect("let go");
    }
}

/// Makes the player do what was asked of it so far, and gives how things are then.
fn asked(rig: &Rig<Watched>) -> PlayerSnapshot {
    let mark = rig.player.snapshot().replaygain.preamp_db + 0.001;
    rig.send(Command::SetReplayGain(ReplayGainSettings {
        preamp_db: mark,
        ..Default::default()
    }));
    rig.wait("the answer", |s| s.replaygain.preamp_db == mark)
}

fn some_command(
    rng: &mut fastrand::Rng,
    s: &PlayerSnapshot,
    songs: &[TrackId],
    long: TrackId,
) -> Command {
    let some = |rng: &mut fastrand::Rng, up_to: usize| -> Vec<TrackId> {
        (0..rng.usize(1..=up_to))
            .map(|_| {
                if rng.u8(..8) == 0 {
                    long
                } else {
                    songs[rng.usize(..songs.len())]
                }
            })
            .collect()
    };
    let item = |rng: &mut fastrand::Rng| match s.queue.len() {
        0 => 1,
        len => s.queue[rng.usize(..len)].id,
    };
    match rng.usize(..26) {
        0 | 1 => {
            let tracks = some(rng, 8);
            let start_index = rng.usize(..tracks.len());
            Command::PlayTracks {
                tracks,
                start_index,
            }
        }
        2 => play(&[long], 0),
        3 | 4 => Command::PlayNext(some(rng, 3)),
        5 | 6 => Command::Enqueue(some(rng, 4)),
        7 => Command::JumpTo(item(rng)),
        8 => Command::RemoveItems(vec![item(rng), item(rng)]),
        9 => Command::MoveItems {
            ids: vec![item(rng), item(rng)],
            to_index: rng.usize(..=s.queue.len()),
        },
        10 => Command::Next,
        11 => Command::Previous,
        // (Into the long one: beyond the half minute from which its place is kept.)
        12 | 13 => Command::SeekTo(rng.u64(..1_300_000)),
        14 => Command::SeekRelative(rng.i64(-90_000..90_000)),
        15 => Command::SetVolume(rng.f32()),
        16 | 17 => Command::SetShuffle(rng.bool()),
        18 => Command::SetShuffleByAlbum(rng.bool()),
        19 => {
            Command::SetRepeat([RepeatMode::Off, RepeatMode::One, RepeatMode::All][rng.usize(..3)])
        }
        20 => Command::Pause,
        21 | 22 => Command::Play,
        23 => Command::SaveSession,
        24 => Command::SetRadio(rng.bool()),
        _ => Command::Stop,
    }
}

/// The plays the player told of, with how long each was listened to in the end; and the
/// place each long song was left off at.
fn as_said(said: &[Said]) -> (Vec<(TrackId, Option<u64>)>, Option<u64>) {
    let (mut plays, mut place) = (Vec::<(TrackId, Option<u64>)>::new(), None);
    for what in said {
        match *what {
            Said::Play(id) => plays.push((id, None)),
            Said::Listened(id, ms) => {
                if let Some(play) = plays.iter_mut().rev().find(|play| play.0 == id) {
                    play.1 = Some(ms);
                }
            }
            Said::Place(_, at) => place = at,
        }
    }
    (plays, place)
}

fn number(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|n| n.parse().ok())
}

/// Songs are played, the queue is changed, songs are left off and gone on with, while the
/// database is held by another program or cannot be written, and the app is quit in the
/// middle of it, several times over. After each quit the database has every play once,
/// with the time it was listened to, and the place in the long song; and the player that
/// starts then stands where the last one was: the same queue in the same order, also
/// when shuffle is switched off, the same song, place, volume and repeat mode, silent.
#[test]
fn what_the_player_says_is_in_the_library_whatever_becomes_of_the_database() {
    let seeds: Vec<u64> = match number("ONEUM_MODEL_SEED") {
        Some(one) => vec![one],
        None => (1..=number("ONEUM_MODEL_SEEDS").unwrap_or(4)).collect(),
    };
    let left = Mutex::new(seeds);
    let failed = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..number("ONEUM_MODEL_THREADS").unwrap_or(4) {
            scope.spawn(|| {
                loop {
                    let next = left.lock().expect("lock").pop();
                    let Some(seed) = next else { break };
                    if let Err(why) = std::panic::catch_unwind(|| several_runs(seed)) {
                        let why = why.downcast_ref::<String>().cloned().unwrap_or_default();
                        eprintln!("seed {seed}: {why}\n");
                        failed.lock().expect("lock").push(seed);
                    }
                }
            });
        }
    });
    let failed = failed.into_inner().expect("lock");
    assert!(failed.is_empty(), "failed for the seeds {failed:?}");
}

fn several_runs(seed: u64) {
    let mut rng = fastrand::Rng::with_seed(seed.wrapping_mul(0x2545_F491));
    let env = TestEnv::new();
    let (library, songs, long) = library_of_songs(&env);
    library.shutdown();
    drop(library);
    let db_file = env.paths().data_dir.join("library.db");
    let mut told: Vec<Said> = Vec::new();
    let mut before: Option<Session> = None;
    for run in 0..4 {
        let library = env.open();
        let host = Watched::new(&library);
        let config = PlayerConfig {
            default_volume: 0.7,
            resume_long_tracks: true,
            ..Default::default()
        };
        let end = Arc::new(AtomicBool::new(false));
        let mut story: Vec<String> = Vec::new();
        std::thread::scope(|scope| {
            let rig = Rig::on(host.clone(), config, |_| {});
            rig.keep_audio.store(false, Ordering::Relaxed);
            // What the last run left: here again, and silent.
            let mut s = asked(&rig);
            if let Some(was) = &before {
                let current = was.queue.current;
                assert_eq!(*s.queue, was.queue.items, "run {run}: the queue");
                assert_eq!(s.queue_index, current, "run {run}: the song");
                assert_eq!((s.shuffle, s.repeat), (was.queue.shuffle, was.queue.repeat));
                assert!(
                    (s.volume - was.volume).abs() < 1e-6,
                    "{} {}",
                    s.volume,
                    was.volume
                );
                if current.is_some() {
                    assert_eq!(
                        (s.state, s.position_ms),
                        (PlayState::Paused, was.position_ms)
                    );
                } else {
                    assert_eq!(s.state, PlayState::Idle);
                }
                // (Songs added while it was shuffled are at the end then.)
                if was.queue.shuffle && rng.bool() {
                    rig.send(Command::SetShuffle(false));
                    s = asked(&rig);
                    let ids: Vec<u64> = s.queue.iter().map(|item| item.id).collect();
                    assert_eq!(ids, was.queue.unshuffled, "run {run}: the order before");
                }
            }
            if run == 3 {
                return;
            }
            let (held, file) = (end.clone(), &db_file);
            let seed = rng.u64(..);
            scope.spawn(move || disturb(file, seed, &held));
            for _ in 0..rng.usize(20..70) {
                let command = some_command(&mut rng, &s, &songs, long);
                story.push(format!("{command:?}").chars().take(120).collect());
                rig.send(command);
                std::thread::sleep(Duration::from_millis(match rng.u8(..6) {
                    0 => rng.u64(..400),
                    1 | 2 => rng.u64(..60),
                    _ => 0,
                }));
                s = rig.player.snapshot();
            }
            // The app is quit, while the database may still be held.
            end.store(true, Ordering::Relaxed);
        });
        let story = || story.join("\n  ");
        before = host.saved.lock().expect("lock").clone();
        told.extend(host.said.lock().expect("lock").iter().copied());
        // (The host writes what is left before it goes.)
        let host = Arc::into_inner(host).expect("the player has let go of it");
        drop(host);
        library.shutdown();
        drop(library);

        let db = rusqlite::Connection::open(&db_file).expect("db");
        let mut rows = db
            .prepare("SELECT track_id, listened_ms FROM history ORDER BY id")
            .expect("query");
        let plays: Vec<(TrackId, Option<u64>)> = rows
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get::<_, Option<i64>>(1)?.map(|ms| ms as u64),
                ))
            })
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("history");
        let (said, place) = as_said(&told);
        assert_eq!(plays, said, "run {run}: the plays\n  {}", story());
        let kept: Option<u64> = db
            .query_row(
                "SELECT position_ms FROM resume_points WHERE track_id = ?1",
                [long],
                |row| row.get::<_, i64>(0),
            )
            .ok()
            .map(|ms| ms as u64);
        assert_eq!(
            kept,
            place,
            "run {run}: the place in the long song\n  {}",
            story()
        );
        let library = env.open();
        for id in songs.iter().chain([&long]) {
            let count = said.iter().filter(|play| play.0 == *id).count();
            let track = library.track(*id).expect("track");
            assert_eq!(track.play_count as usize, count, "{}", story());
        }
        library.shutdown();
    }
}
