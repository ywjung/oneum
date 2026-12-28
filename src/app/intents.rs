//! What an iPhone's system asks the app to do without its screen: the buttons of the
//! home screen widgets, Siri and the Shortcuts app (ios/Intents; how the words get
//! here: `platform::ios::intents`).
//!
//! Each request goes the way a button of the app goes, through the player's commands,
//! and is answered from what came of it: "done" is said when the music plays (or is
//! silent, or is at another song), not when the command was sent. What keeps a request
//! from being carried out has a name of its own ([`Refusal`]), which the system tells
//! the listener in words (ios/Intents/PlayerIntents.swift).
use super::Core;
use crate::library::Library;
use crate::model::TrackId;
use crate::playback::{Command, Notice, PlayState, PlayerHandle, PlayerSnapshot};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// How long apart the player is looked at while its answer is waited for.
const LOOK_AGAIN: Duration = Duration::from_millis(10);

/// What can be asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    Play,
    Pause,
    /// Pauses what plays, or plays what is paused.
    Toggle,
    Next,
    Previous,
    /// All songs marked as favorites, in a shuffled order.
    ShuffleFavorites,
    /// The playlist of this id, from its first song.
    PlayPlaylist(i64),
}

impl Request {
    /// The request in the words of ios/Intents: a name, and for a playlist its id.
    pub fn parse(words: &str) -> Option<Request> {
        let mut words = words.split(' ');
        let request = match words.next()? {
            "play" => Request::Play,
            "pause" => Request::Pause,
            "toggle" => Request::Toggle,
            "next" => Request::Next,
            "previous" => Request::Previous,
            "shuffle_favorites" => Request::ShuffleFavorites,
            "play_playlist" => Request::PlayPlaylist(words.next()?.parse().ok()?),
            _ => return None,
        };
        words.next().is_none().then_some(request)
    }
}

/// Why a request was not carried out. The numbers are those of `OneumProblem` in
/// ios/Intents/PlayerIntents.swift (0 is "done").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum Refusal {
    /// The app or its player did not get ready in time.
    NotReady = 1,
    /// The queue is empty.
    NothingToPlay = 2,
    /// "Next" at the last song of the queue: playing has ended there.
    LastSong = 3,
    NoFavorites = 4,
    /// The playlist is not in the library any more.
    PlaylistGone = 5,
    PlaylistEmpty = 6,
    /// The library knows that none of the files can be read now.
    FilesMissing = 7,
    /// The files could not be played.
    CannotPlay = 8,
    /// Something else has the sound and does not give it up (a call).
    SoundTaken = 9,
    /// The sound output could not be opened.
    NoOutput = 10,
    /// The song was still being opened when the time for an answer was up.
    StillLoading = 11,
}

/// How long an answer may take.
#[derive(Debug, Clone, Copy)]
pub struct Patience {
    /// Until the player has the queue of the last run back.
    pub ready: Duration,
    /// From then on until what was asked for has happened.
    pub done: Duration,
}

/// What has to be the case for a request to be done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wanted {
    Music,
    Silence,
    /// The song after or before; it plays where music was playing (`playing`).
    AnotherSong {
        playing: bool,
    },
}

/// The player as it was found, as far as an answer depends on it.
#[derive(Debug, Clone, Copy)]
struct Seen {
    state: PlayState,
    /// What the player has complained of since the request was made.
    problem: Option<Refusal>,
}

impl Seen {
    /// `notices`: how many the player had given when the request was made.
    fn of(now: &PlayerSnapshot, notices: u64) -> Seen {
        let problem = now
            .notice
            .as_ref()
            .filter(|_| now.notice_seq != notices)
            .map(|notice| match notice {
                Notice::TrackSkipped { .. } | Notice::TooManyFailures => Refusal::CannotPlay,
                Notice::DeviceLost | Notice::OutputUnavailable(_) => Refusal::NoOutput,
            });
        Seen {
            state: now.state,
            problem,
        }
    }
}

/// The answer to a request the player has carried out, once there is one: `None` while
/// what is wanted is on its way.
fn came_of_it(wanted: Wanted, now: &Seen) -> Option<Result<(), Refusal>> {
    let on_its_way = is_on(now.state);
    match (wanted, now.state) {
        (Wanted::Silence, _) => (!on_its_way).then_some(Ok(())),
        (_, PlayState::Idle) => Some(Err(Refusal::NothingToPlay)),
        // (Or the songs after it were passed over, and there the queue ended.)
        (Wanted::AnotherSong { .. }, PlayState::Ended) => {
            Some(Err(now.problem.unwrap_or(Refusal::LastSong)))
        }
        (Wanted::AnotherSong { playing: false }, _) => Some(Ok(())),
        (_, PlayState::Playing) => Some(Ok(())),
        (_, PlayState::Loading | PlayState::Seeking) => None,
        // (Played to its end since it was asked for, or passed over.)
        (_, PlayState::Ended) => Some(now.problem.map_or(Ok(()), Err)),
        (_, PlayState::Error) => Some(Err(now.problem.unwrap_or(Refusal::CannotPlay))),
        // Asked to play and paused all the same: see `PlayerHost::may_sound`.
        (_, PlayState::Paused) => Some(Err(match now.problem {
            Some(Refusal::NoOutput) => Refusal::NoOutput,
            _ => Refusal::SoundTaken,
        })),
    }
}

/// Whether the listener finds music on: it plays, or is about to.
fn is_on(state: PlayState) -> bool {
    matches!(
        state,
        PlayState::Playing | PlayState::Loading | PlayState::Seeking
    )
}

/// The songs of a list as they are queued, and which of them is played first: `pick`
/// chooses it among those that can be read (it is told how many). The others are queued
/// too, as they are when the list is played in the app: they are passed over, and play
/// when they are back. `None`: none can be read.
fn choose(
    songs: &[(TrackId, bool)],
    pick: impl FnOnce(usize) -> usize,
) -> Option<(Vec<TrackId>, usize)> {
    let there: Vec<usize> = (0..songs.len()).filter(|&i| songs[i].1).collect();
    if there.is_empty() {
        return None;
    }
    let start = there[pick(there.len())];
    Some((songs.iter().map(|(id, _)| *id).collect(), start))
}

/// The commands that play `songs`, shuffled or in their order.
fn play_list(songs: &[(TrackId, bool)], shuffled: bool) -> Result<Vec<Command>, Refusal> {
    let pick = |there: usize| {
        if shuffled {
            fastrand::usize(..there)
        } else {
            0
        }
    };
    let (tracks, start_index) = choose(songs, pick).ok_or(Refusal::FilesMissing)?;
    Ok(vec![
        Command::SetShuffle(shuffled),
        Command::PlayTracks {
            tracks,
            start_index,
        },
    ])
}

fn favorites(library: &Library) -> Result<Vec<Command>, Refusal> {
    let songs: Vec<(TrackId, bool)> = library
        .snapshot()
        .tracks
        .iter()
        .filter(|track| track.favorite)
        .map(|track| (track.id, track.available))
        .collect();
    if songs.is_empty() {
        return Err(Refusal::NoFavorites);
    }
    play_list(&songs, true)
}

fn playlist(library: &Library, id: i64) -> Result<Vec<Command>, Refusal> {
    if !library.playlists().iter().any(|list| list.id == id) {
        return Err(Refusal::PlaylistGone);
    }
    let songs: Vec<(TrackId, bool)> = library
        .playlist_items(id)
        .iter()
        .filter_map(|item| library.track(item.track_id))
        .map(|track| (track.id, track.available))
        .collect();
    if songs.is_empty() {
        return Err(Refusal::PlaylistEmpty);
    }
    play_list(&songs, false)
}

/// Looks at the player until `answer` has one, for no longer than `patience`.
fn wait_for<T>(
    player: &PlayerHandle,
    patience: Duration,
    answer: impl Fn(&PlayerSnapshot) -> Option<T>,
) -> Option<T> {
    let until = Instant::now() + patience;
    loop {
        if let Some(answer) = answer(&player.snapshot()) {
            return Some(answer);
        }
        if Instant::now() >= until {
            return None;
        }
        std::thread::sleep(LOOK_AGAIN);
    }
}

/// Carries `request` out and says what came of it. Waits for that, so not to be called
/// on the main thread. One request at a time (the caller sees to that).
pub fn carry_out(core: &Core, request: Request, patience: Patience) -> Result<(), Refusal> {
    static TICKETS: AtomicU64 = AtomicU64::new(1);
    let player = &core.player;
    // The app may have been started for this request. The player shows itself (its
    // queue has a revision) once it has the queue of the last run back.
    let before = wait_for(player, patience.ready, |now| {
        (now.queue_revision > 0).then(|| now.clone())
    })
    .ok_or(Refusal::NotReady)?;
    let playing = is_on(before.state);
    let (commands, wanted) = match request {
        Request::Toggle if playing => (vec![Command::Pause], Wanted::Silence),
        Request::Pause => (vec![Command::Pause], Wanted::Silence),
        Request::Play | Request::Toggle => (vec![Command::Play], Wanted::Music),
        Request::Next => (vec![Command::Next], Wanted::AnotherSong { playing }),
        Request::Previous => (vec![Command::Previous], Wanted::AnotherSong { playing }),
        Request::ShuffleFavorites => (favorites(&core.library)?, Wanted::Music),
        Request::PlayPlaylist(id) => (playlist(&core.library, id)?, Wanted::Music),
    };
    for command in commands {
        player.send(command);
    }
    // Written at once: an app that was woken for this and does not play is put to
    // sleep again right after the answer, and may be ended there.
    player.send(Command::SaveSession);
    let ticket = TICKETS.fetch_add(1, Ordering::Relaxed);
    player.send(Command::Ticket(ticket));
    let mut carried_out = false;
    let deadline = Instant::now() + patience.done;
    loop {
        let now = player.snapshot();
        // (What the player shows before it has the ticket is how things stood.)
        carried_out |= now.ticket >= ticket;
        if carried_out && let Some(answer) = came_of_it(wanted, &Seen::of(&now, before.notice_seq))
        {
            return answer;
        }
        if Instant::now() >= deadline {
            return Err(if carried_out {
                Refusal::StillLoading
            } else {
                Refusal::NotReady
            });
        }
        std::thread::sleep(LOOK_AGAIN);
    }
}

/// The playlists of the library as JSON (`[{"id": 3, "name": "…"}, …]`), for the list
/// to choose from in Shortcuts.
pub fn playlists(library: &Library) -> String {
    let lists: Vec<serde_json::Value> = library
        .playlists()
        .into_iter()
        .map(|list| serde_json::json!({ "id": list.id, "name": list.name }))
        .collect();
    serde_json::Value::Array(lists).to_string()
}

/// Whether the app has its window. Started by the system for a request it has none, and
/// what the window's coming brings (the lock screen's controls) is not there either.
#[cfg(target_os = "ios")]
pub fn has_window(core: &Core) -> bool {
    core.repaint.get().is_some()
}

/// The song the player is at, for the widgets.
#[cfg(target_os = "ios")]
pub fn song_now(core: &Core) -> Option<crate::platform::nowplaying::NowPlayingInfo> {
    core.now_playing().map(|(info, _)| info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::headless;
    use crate::i18n::Lang;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    const PATIENCE: Patience = Patience {
        ready: Duration::from_secs(20),
        done: Duration::from_secs(20),
    };

    #[test]
    fn requests_are_read_as_the_swift_side_writes_them() {
        for (words, request) in [
            ("play", Request::Play),
            ("pause", Request::Pause),
            ("toggle", Request::Toggle),
            ("next", Request::Next),
            ("previous", Request::Previous),
            ("shuffle_favorites", Request::ShuffleFavorites),
            ("play_playlist 12", Request::PlayPlaylist(12)),
        ] {
            assert_eq!(Request::parse(words), Some(request), "{words}");
        }
        for words in [
            "",
            " ",
            "Play",
            "play now",
            "stop",
            "play_playlist",
            "play_playlist x",
            "play_playlist 1 2",
            "play_playlist 99999999999999999999",
        ] {
            assert_eq!(Request::parse(words), None, "{words:?}");
        }
    }

    /// What the Swift side tells the listener goes by the numbers.
    #[test]
    fn the_reasons_have_the_same_numbers_on_the_swift_side() {
        let reasons = [
            Refusal::NotReady,
            Refusal::NothingToPlay,
            Refusal::LastSong,
            Refusal::NoFavorites,
            Refusal::PlaylistGone,
            Refusal::PlaylistEmpty,
            Refusal::FilesMissing,
            Refusal::CannotPlay,
            Refusal::SoundTaken,
            Refusal::NoOutput,
            Refusal::StillLoading,
        ];
        let here: Vec<String> = reasons
            .iter()
            .map(|reason| format!("{reason:?} = {}", *reason as i32).to_lowercase())
            .collect();
        let swift = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("ios/Intents/PlayerIntents.swift"),
        )
        .unwrap();
        let there: Vec<String> = swift
            .lines()
            .filter_map(|line| line.trim().strip_prefix("case "))
            .filter(|case| case.contains(" = "))
            .map(str::to_lowercase)
            .collect();
        assert_eq!(here, there);
    }

    /// What the player showed when it was looked at.
    fn seen(state: PlayState) -> Seen {
        Seen {
            state,
            problem: None,
        }
    }

    #[test]
    fn music_that_was_asked_for_is_answered_when_it_plays() {
        let on = |now: Seen| came_of_it(Wanted::Music, &now);
        assert_eq!(on(seen(PlayState::Playing)), Some(Ok(())));
        // On its way: not an answer yet.
        assert_eq!(on(seen(PlayState::Loading)), None);
        assert_eq!(on(seen(PlayState::Seeking)), None);
        // Paused again by itself: the sound was not to be had.
        assert_eq!(on(seen(PlayState::Paused)), Some(Err(Refusal::SoundTaken)));
        assert_eq!(
            on(Seen {
                problem: Some(Refusal::NoOutput),
                ..seen(PlayState::Paused)
            }),
            Some(Err(Refusal::NoOutput))
        );
        assert_eq!(on(seen(PlayState::Idle)), Some(Err(Refusal::NothingToPlay)));
        assert_eq!(on(seen(PlayState::Error)), Some(Err(Refusal::CannotPlay)));
        // At its end already: heard (a song of a second), or passed over as one that
        // cannot be played.
        assert_eq!(on(seen(PlayState::Ended)), Some(Ok(())));
        assert_eq!(
            on(Seen {
                problem: Some(Refusal::CannotPlay),
                ..seen(PlayState::Ended)
            }),
            Some(Err(Refusal::CannotPlay))
        );
        // A song was passed over, and the one after it plays: music plays.
        assert_eq!(
            on(Seen {
                problem: Some(Refusal::CannotPlay),
                ..seen(PlayState::Playing)
            }),
            Some(Ok(()))
        );
    }

    #[test]
    fn silence_and_another_song_are_answered_as_they_are() {
        for state in [
            PlayState::Paused,
            PlayState::Idle,
            PlayState::Ended,
            PlayState::Error,
        ] {
            assert_eq!(came_of_it(Wanted::Silence, &seen(state)), Some(Ok(())));
        }
        assert_eq!(came_of_it(Wanted::Silence, &seen(PlayState::Playing)), None);

        let moved = |state| came_of_it(Wanted::AnotherSong { playing: false }, &seen(state));
        assert_eq!(moved(PlayState::Paused), Some(Ok(())));
        assert_eq!(moved(PlayState::Ended), Some(Err(Refusal::LastSong)));
        assert_eq!(moved(PlayState::Idle), Some(Err(Refusal::NothingToPlay)));
        let moved = |state| came_of_it(Wanted::AnotherSong { playing: true }, &seen(state));
        assert_eq!(moved(PlayState::Loading), None);
        assert_eq!(moved(PlayState::Playing), Some(Ok(())));
        assert_eq!(moved(PlayState::Ended), Some(Err(Refusal::LastSong)));
        assert_eq!(moved(PlayState::Paused), Some(Err(Refusal::SoundTaken)));
        assert_eq!(moved(PlayState::Error), Some(Err(Refusal::CannotPlay)));
        // The songs that were left could not be played.
        assert_eq!(
            came_of_it(
                Wanted::AnotherSong { playing: true },
                &Seen {
                    problem: Some(Refusal::CannotPlay),
                    ..seen(PlayState::Ended)
                }
            ),
            Some(Err(Refusal::CannotPlay))
        );
    }

    #[test]
    fn a_list_is_played_from_a_song_that_is_there() {
        let songs = [(1, false), (2, true), (3, false), (4, true)];
        // In order: from the first one that can be read, with the whole list queued.
        assert_eq!(choose(&songs, |_| 0), Some((vec![1, 2, 3, 4], 1)),);
        // Shuffled: any of those that can be read, and only of those.
        let mut starts = Vec::new();
        for pick in 0..2 {
            let (_, start) = choose(&songs, |there| {
                assert_eq!(there, 2);
                pick
            })
            .unwrap();
            starts.push(start);
        }
        assert_eq!(starts, [1, 3]);
        assert_eq!(choose(&[(1, false)], |_| 0), None);
        assert_eq!(choose(&[], |_| 0), None);
    }

    /// 16-bit mono PCM at 8000 Hz, `seconds` long.
    fn wav(path: &Path, seconds: u32) {
        let data = vec![1u8; (seconds * 16_000) as usize];
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&8000u32.to_le_bytes());
        bytes.extend_from_slice(&16000u32.to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&data);
        std::fs::write(path, bytes).unwrap();
    }

    /// The app without a window, with `songs` songs of two minutes each.
    struct App {
        core: Arc<Core>,
        songs: Vec<TrackId>,
        files: Vec<PathBuf>,
        _device: headless::Device,
        _dir: tempfile::TempDir,
    }

    impl App {
        fn with(songs: usize) -> App {
            let dir = tempfile::tempdir().unwrap();
            let files: Vec<PathBuf> = (0..songs)
                .map(|number| {
                    let file = dir.path().join(format!("song {number}.wav"));
                    // (Of different lengths: two files that are alike are one song.)
                    wav(&file, 120 + number as u32);
                    file
                })
                .collect();
            let (startup, device) = headless::start(dir.path(), Lang::En);
            let core = startup.core;
            let songs = core.library.import_files(&files);
            assert_eq!(songs.len(), files.len());
            App {
                core,
                songs,
                files,
                _device: device,
                _dir: dir,
            }
        }

        fn ask(&self, request: Request) -> Result<(), Refusal> {
            carry_out(&self.core, request, PATIENCE)
        }

        fn state(&self) -> PlayState {
            self.core.player.snapshot().state
        }

        fn song(&self) -> Option<TrackId> {
            self.core.player.snapshot().current.map(|now| now.track_id)
        }
    }

    impl Drop for App {
        fn drop(&mut self) {
            self.core.shutdown();
        }
    }

    #[test]
    fn nothing_to_play_is_said_and_not_called_done() {
        let app = App::with(0);
        assert_eq!(app.ask(Request::Play), Err(Refusal::NothingToPlay));
        assert_eq!(app.ask(Request::Toggle), Err(Refusal::NothingToPlay));
        assert_eq!(app.ask(Request::Next), Err(Refusal::NothingToPlay));
        assert_eq!(app.ask(Request::Previous), Err(Refusal::NothingToPlay));
        assert_eq!(
            app.ask(Request::ShuffleFavorites),
            Err(Refusal::NoFavorites)
        );
        assert_eq!(
            app.ask(Request::PlayPlaylist(7)),
            Err(Refusal::PlaylistGone)
        );
        let empty = app.core.library.create_playlist("Empty").unwrap();
        assert_eq!(
            app.ask(Request::PlayPlaylist(empty)),
            Err(Refusal::PlaylistEmpty)
        );
        // Nothing plays: that is what "pause" asks for.
        assert_eq!(app.ask(Request::Pause), Ok(()));
        assert_eq!(app.state(), PlayState::Idle);
    }

    #[test]
    fn a_playlist_plays_in_its_order_and_the_controls_do_what_they_say() {
        let app = App::with(3);
        let order = [app.songs[2], app.songs[0], app.songs[1]];
        let list = app
            .core
            .library
            .create_playlist_with("Evening", &order)
            .unwrap();
        // (Shuffling was on: a playlist that is asked for by name plays in order.)
        app.core.player.send(Command::SetShuffle(true));
        assert_eq!(app.ask(Request::PlayPlaylist(list)), Ok(()));
        // What is answered has happened: nothing is waited for here.
        assert_eq!(app.state(), PlayState::Playing);
        let snap = app.core.player.snapshot();
        assert!(!snap.shuffle);
        assert_eq!(
            snap.queue.iter().map(|item| item.track).collect::<Vec<_>>(),
            order
        );
        assert_eq!(app.song(), Some(order[0]));

        assert_eq!(app.ask(Request::Toggle), Ok(()));
        assert_eq!(app.state(), PlayState::Paused);
        // Another song while paused: it stands there, paused.
        assert_eq!(app.ask(Request::Next), Ok(()));
        assert_eq!(
            (app.state(), app.song()),
            (PlayState::Paused, Some(order[1]))
        );
        assert_eq!(app.ask(Request::Previous), Ok(()));
        assert_eq!(
            (app.state(), app.song()),
            (PlayState::Paused, Some(order[0]))
        );
        assert_eq!(app.ask(Request::Toggle), Ok(()));
        assert_eq!(app.state(), PlayState::Playing);
        assert_eq!(app.ask(Request::Play), Ok(()), "it plays already");
        assert_eq!(app.ask(Request::Next), Ok(()));
        assert_eq!(app.ask(Request::Next), Ok(()));
        assert_eq!(
            (app.state(), app.song()),
            (PlayState::Playing, Some(order[2]))
        );
        // There is no song after the last one.
        assert_eq!(app.ask(Request::Next), Err(Refusal::LastSong));
        assert_eq!(app.state(), PlayState::Ended);
        assert_eq!(app.ask(Request::Play), Ok(()), "from the beginning again");
        assert_eq!(
            (app.state(), app.song()),
            (PlayState::Playing, Some(order[0]))
        );
        assert_eq!(app.ask(Request::Pause), Ok(()));
        assert_eq!(app.ask(Request::Pause), Ok(()), "and silent it stays");
        assert_eq!(app.state(), PlayState::Paused);
    }

    #[test]
    fn favorites_are_shuffled_and_nothing_else_is_played() {
        let app = App::with(4);
        assert_eq!(
            app.ask(Request::ShuffleFavorites),
            Err(Refusal::NoFavorites)
        );
        assert_eq!(app.state(), PlayState::Idle);
        let loved = [app.songs[1], app.songs[3]];
        app.core.library.set_favorite(&loved, true).unwrap();
        assert_eq!(app.ask(Request::ShuffleFavorites), Ok(()));
        let snap = app.core.player.snapshot();
        assert_eq!(snap.state, PlayState::Playing);
        assert!(snap.shuffle);
        let mut queued: Vec<TrackId> = snap.queue.iter().map(|item| item.track).collect();
        queued.sort_unstable();
        let mut loved = loved.to_vec();
        loved.sort_unstable();
        assert_eq!(queued, loved);
    }

    /// Files that are gone are told as such, whether the library knows of it already or
    /// the player finds out.
    #[test]
    fn songs_that_cannot_be_played_are_not_called_playing() {
        let app = App::with(2);
        let list = app
            .core
            .library
            .create_playlist_with("Gone", &app.songs)
            .unwrap();
        for file in &app.files {
            std::fs::write(file, b"no music any more").unwrap();
        }
        assert_eq!(
            app.ask(Request::PlayPlaylist(list)),
            Err(Refusal::CannotPlay)
        );
        for file in &app.files {
            std::fs::remove_file(file).unwrap();
        }
        app.core.library.rescan();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while app
            .core
            .library
            .snapshot()
            .tracks
            .iter()
            .any(|track| track.available)
        {
            assert!(std::time::Instant::now() < deadline, "still there");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            app.ask(Request::PlayPlaylist(list)),
            Err(Refusal::FilesMissing)
        );
    }

    #[test]
    fn the_playlists_are_listed_with_their_names_as_they_are() {
        let app = App::with(0);
        assert_eq!(playlists(&app.core.library), "[]");
        let names = ["아침", "Tab\tand \"quotes\"", "Night"];
        let ids = names.map(|name| app.core.library.create_playlist(name).unwrap());
        let listed: serde_json::Value =
            serde_json::from_str(&playlists(&app.core.library)).unwrap();
        assert_eq!(listed.as_array().map(Vec::len), Some(3));
        for (id, name) in ids.iter().zip(names) {
            assert!(
                listed
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!({ "id": id, "name": name })),
                "{name}: {listed}"
            );
        }
    }
}
