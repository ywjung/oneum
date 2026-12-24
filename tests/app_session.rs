//! The glue between the player and the library: session persistence and track lookup.
mod net_support;

use oneum::app::host::LibraryHost;
use oneum::library::{Library, LibraryPaths};
use oneum::playback::{PlayerHost, QueueItem, QueueState, RepeatMode, Session};
use std::path::Path;
use std::sync::Arc;

fn write_wav(path: &Path, frames: u32) {
    let data: Vec<u8> = (0..frames)
        .flat_map(|i| (((i % 64) as i16 - 32) * 200).to_le_bytes())
        .collect();
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
    bytes.extend_from_slice(&1u16.to_le_bytes()); // mono
    bytes.extend_from_slice(&8000u32.to_le_bytes());
    bytes.extend_from_slice(&16000u32.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&data);
    std::fs::write(path, bytes).expect("write wav");
}

fn open(dir: &Path) -> Arc<Library> {
    let paths = LibraryPaths {
        data_dir: dir.join("data"),
        cache_dir: dir.join("cache"),
    };
    std::fs::create_dir_all(&paths.data_dir).expect("data dir");
    std::fs::create_dir_all(&paths.cache_dir).expect("cache dir");
    Library::open(paths).expect("library opens").0
}

#[test]
fn session_survives_a_restart_and_tracks_resolve() {
    let dir = tempfile::tempdir().expect("temp dir");
    let music = dir.path().join("music");
    std::fs::create_dir_all(&music).expect("music dir");
    write_wav(&music.join("하나.wav"), 4000);
    write_wav(&music.join("둘.wav"), 8000);

    let library = open(dir.path());
    let ids = library.import_files(&[music.join("하나.wav"), music.join("둘.wav")]);
    assert_eq!(ids.len(), 2);
    let host = LibraryHost::new(library.clone(), || {});
    assert!(
        host.load_session().is_none(),
        "a fresh profile has no session"
    );

    let playable = host.track(ids[1]).expect("track resolves");
    assert!(playable.available);
    assert_eq!(playable.duration_ms, 1000);
    assert!(playable.path.ends_with("둘.wav"));
    assert!(host.track(987_654).is_none());

    let session = Session {
        queue: QueueState {
            // The same track twice: queue items are distinct from tracks.
            items: vec![
                QueueItem {
                    id: 11,
                    track: ids[1],
                },
                QueueItem {
                    id: 12,
                    track: ids[0],
                },
                QueueItem {
                    id: 13,
                    track: ids[1],
                },
            ],
            current: Some(2),
            shuffle: true,
            repeat: RepeatMode::One,
            unshuffled: vec![12, 11, 13],
        },
        position_ms: 432,
        volume: 0.37,
    };
    assert!(host.save_session(&session, true));
    host.record_play(ids[0]);
    // A later save without queue changes must not lose the stored queue.
    let mut moved = session.clone();
    moved.position_ms = 777;
    assert!(host.save_session(&moved, false));
    drop(host);
    library.shutdown();
    drop(library);

    let library = open(dir.path());
    let host = LibraryHost::new(library.clone(), || {});
    assert_eq!(host.load_session(), Some(moved));
    assert_eq!(library.recent_plays(10), vec![ids[0]]);
    assert_eq!(library.track(ids[0]).expect("track").play_count, 1);
    library.shutdown();
}

/// A session whose queue cannot be written is not saved in part: what is stored stays
/// the previous session, whole, and the next successful save brings both up to date.
#[test]
fn a_session_is_saved_whole_or_not_at_all() {
    let dir = tempfile::tempdir().expect("temp dir");
    let music = dir.path().join("music");
    std::fs::create_dir_all(&music).expect("music dir");
    for name in ["a.wav", "b.wav", "c.wav"] {
        write_wav(&music.join(name), 4000);
    }
    let library = open(dir.path());
    let ids = library.import_files(&[
        music.join("a.wav"),
        music.join("b.wav"),
        music.join("c.wav"),
    ]);
    let host = LibraryHost::new(library.clone(), || {});
    let session = |tracks: &[i64], current: usize, position_ms: u64| Session {
        queue: QueueState {
            items: tracks
                .iter()
                .enumerate()
                .map(|(i, &track)| QueueItem {
                    id: i as u64 + 1,
                    track,
                })
                .collect(),
            current: Some(current),
            shuffle: false,
            repeat: RepeatMode::Off,
            unshuffled: Vec::new(),
        },
        position_ms,
        volume: 0.5,
    };
    let first = session(&[ids[0], ids[1], ids[2]], 2, 100);
    assert!(host.save_session(&first, true));
    // (Written on the host's own thread: stored before the failure is set up, or the
    // failure would fall on this save too.)
    assert_eq!(host.load_session(), Some(first.clone()));

    // Writing the queue fails (here: a trigger stands in for a full disk).
    let db = rusqlite::Connection::open(dir.path().join("data/library.db")).expect("db");
    db.execute_batch(
        "CREATE TRIGGER fail_queue BEFORE INSERT ON queue \
         BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
    )
    .expect("trigger");
    // (A shuffled queue: the order before shuffling is saved with the queue only.)
    let mut second = session(&[ids[1], ids[0]], 0, 5000);
    second.queue.shuffle = true;
    second.queue.unshuffled = vec![2, 1];
    host.save_session(&second, true);
    // Not "the new current item of the old queue": the old session, unchanged.
    assert_eq!(host.load_session(), Some(first));

    db.execute_batch("DROP TRIGGER fail_queue")
        .expect("drop trigger");
    // The queue that could not be written is kept, and written with the next save
    // that comes, though that one is only of the position: with the order that
    // belongs to it, which that save does not bring.
    assert!(host.save_session(&second, false));
    assert_eq!(host.load_session(), Some(second));
    library.shutdown();
}

/// The song that plays is kept as itself, not as a place in the queue: when an
/// entry before it is gone by the next start (its song was taken out of the library
/// while the queue stood), the same song is the current one. And a save of only the
/// position leaves the shuffled order as it was written with the queue.
#[test]
fn the_current_song_is_kept_by_itself_and_the_order_with_the_queue() {
    let dir = tempfile::tempdir().expect("temp dir");
    let music = dir.path().join("music");
    std::fs::create_dir_all(&music).expect("music dir");
    for name in ["a.wav", "b.wav", "c.wav", "d.wav"] {
        write_wav(&music.join(name), 4000);
    }
    let library = open(dir.path());
    let ids = library.import_files(&[
        music.join("a.wav"),
        music.join("b.wav"),
        music.join("c.wav"),
        music.join("d.wav"),
    ]);
    let host = LibraryHost::new(library.clone(), || {});
    let session = Session {
        queue: QueueState {
            items: (0..4)
                .map(|i| QueueItem {
                    id: i as u64 + 1,
                    track: ids[i],
                })
                .collect(),
            current: Some(2),
            shuffle: true,
            repeat: RepeatMode::Off,
            unshuffled: vec![4, 3, 2, 1],
        },
        position_ms: 160_000,
        volume: 0.5,
    };
    assert!(host.save_session(&session, true));
    // Saves of the position alone do not carry the order.
    let db = rusqlite::Connection::open(dir.path().join("data/library.db")).expect("db");
    let meta = |db: &rusqlite::Connection| -> String {
        db.query_row(
            "SELECT value FROM kv WHERE key = 'playback_session'",
            [],
            |r| r.get(0),
        )
        .expect("meta")
    };
    let mut later = session.clone();
    later.position_ms = 170_000;
    // (Given another order without its queue: it is not what is written.)
    later.queue.unshuffled = vec![1, 2, 3, 4];
    assert!(host.save_session(&later, false));
    // (Written on the host's own thread: waited for before the file is read here.)
    host.flush();
    assert!(!meta(&db).contains("unshuffled"), "{}", meta(&db));
    let loaded = host.load_session().expect("session");
    assert_eq!(loaded.queue.unshuffled, vec![4, 3, 2, 1]);
    assert_eq!(loaded.position_ms, 170_000);

    // The first song goes while the queue stands (no save of the queue after it).
    db.execute("DELETE FROM queue WHERE item_id = 1", [])
        .expect("drop the first entry");
    let loaded = host.load_session().expect("session");
    assert_eq!(loaded.queue.items.len(), 3);
    let current = loaded.queue.current.expect("a current item");
    assert_eq!(loaded.queue.items[current].track, ids[2], "the same song");
    library.shutdown();
}

/// A library of a few short songs, its host, and a session of them in their order
/// with the one at `current` playing, left off at `position_ms`.
fn hosted(dir: &Path, songs: usize) -> (Arc<Library>, LibraryHost, Vec<i64>) {
    let music = dir.join("music");
    std::fs::create_dir_all(&music).expect("music dir");
    let files: Vec<_> = (0..songs).map(|n| music.join(format!("{n}.wav"))).collect();
    for file in &files {
        write_wav(file, 4000);
    }
    let library = open(dir);
    let ids = library.import_files(&files);
    assert_eq!(ids.len(), songs);
    let host = LibraryHost::new(library.clone(), || {});
    (library, host, ids)
}

fn session_of(tracks: &[i64], current: Option<usize>, position_ms: u64) -> Session {
    Session {
        queue: QueueState {
            items: tracks
                .iter()
                .enumerate()
                .map(|(at, &track)| QueueItem {
                    id: at as u64 + 1,
                    track,
                })
                .collect(),
            current,
            shuffle: false,
            repeat: RepeatMode::Off,
            unshuffled: Vec::new(),
        },
        position_ms,
        volume: 0.5,
    }
}

/// The queue as the database holds it, read beside the app: the tracks in order.
fn stored_queue(db: &rusqlite::Connection) -> Vec<i64> {
    let mut stmt = db
        .prepare("SELECT track_id FROM queue ORDER BY position")
        .expect("query");
    let rows = stmt.query_map([], |row| row.get(0)).expect("rows");
    rows.collect::<Result<_, _>>().expect("queue")
}

/// Plays, how long they were listened to and the places left off in songs, which the
/// database refused for a while (a full disk, another program that holds it), are
/// written once it can be asked again: each play once, at the time it was heard, in
/// their order, though the player says nothing more. (They were lost for good.)
#[test]
fn plays_that_could_not_be_written_are_written_once_they_can_be() {
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().expect("temp dir");
    let (library, host, ids) = hosted(dir.path(), 3);
    host.record_play(ids[2]);
    host.record_listened(ids[2], 1_000);
    host.flush();
    let db = rusqlite::Connection::open(dir.path().join("data/library.db")).expect("db");
    let history = |db: &rusqlite::Connection| -> Vec<(i64, i64, Option<i64>)> {
        let mut stmt = db
            .prepare("SELECT track_id, played_at, listened_ms FROM history ORDER BY id")
            .expect("query");
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .expect("rows");
        rows.collect::<Result<_, _>>().expect("history")
    };
    let before = history(&db);
    assert_eq!(before.len(), 1);

    // (Triggers stand in for a full disk or a held file.)
    db.execute_batch(
        "CREATE TRIGGER fail_plays BEFORE INSERT ON history \
         BEGIN SELECT RAISE(ABORT, 'injected failure'); END; \
         CREATE TRIGGER fail_places BEFORE INSERT ON resume_points \
         BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
    )
    .expect("triggers");
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("after 1970")
            .as_secs() as i64
    };
    let from = now();
    host.record_play(ids[0]);
    host.record_listened(ids[0], 2_000);
    host.record_listened(ids[0], 3_000);
    host.set_resume_point(ids[1], Some(60_000));
    host.set_resume_point(ids[1], Some(90_000));
    // (Heard again, after the play above: how long is told of this one.)
    host.record_play(ids[2]);
    host.record_listened(ids[2], 4_000);
    // (Tried, and failed, by the time this returns.)
    host.flush();
    let until = now();
    assert_eq!(
        history(&db),
        before,
        "nothing of it, and the first play as it was"
    );
    assert_eq!(library.track(ids[0]).expect("track").play_count, 0);

    // (A while later: a play written late must not be dated then.)
    while now() <= until {
        std::thread::sleep(Duration::from_millis(50));
    }
    db.execute_batch("DROP TRIGGER fail_plays; DROP TRIGGER fail_places;")
        .expect("drop triggers");
    let deadline = Instant::now() + Duration::from_secs(20);
    while history(&db).len() < 3 || library.resume_point(ids[1]).is_none() {
        assert!(
            Instant::now() < deadline,
            "the plays that could not be written were never written"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    host.flush();
    let after = history(&db);
    assert_eq!(after[0], before[0], "the earlier play is left as it was");
    let told: Vec<(i64, Option<i64>)> = after[1..].iter().map(|play| (play.0, play.2)).collect();
    assert_eq!(told, [(ids[0], Some(3_000)), (ids[2], Some(4_000))]);
    for (_, at, _) in &after[1..] {
        assert!((from..=until).contains(at), "dated when it was heard");
    }
    assert_eq!(library.resume_point(ids[1]), Some(90_000));
    assert_eq!(library.recent_plays(10), [ids[2], ids[0]]);
    let heard = library.track(ids[2]).expect("track");
    assert_eq!(heard.play_count, 2, "each play once");
    assert!((from..=until).contains(&heard.last_played_at.expect("played")));

    // Nothing is written a second time.
    host.flush();
    assert_eq!(history(&db), after);
    library.shutdown();
}

/// A play that was written is not written again because what followed it was refused:
/// how long it was listened to is all that is still to come.
#[test]
fn a_play_that_was_written_is_not_counted_again_for_what_followed_it() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (library, host, ids) = hosted(dir.path(), 2);
    let db = rusqlite::Connection::open(dir.path().join("data/library.db")).expect("db");
    db.execute_batch(
        "CREATE TRIGGER fail_length BEFORE UPDATE OF listened_ms ON history \
         BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
    )
    .expect("trigger");
    host.record_play(ids[0]);
    host.record_listened(ids[0], 5_000);
    // (Behind it: it comes after it once both can be written.)
    host.record_play(ids[1]);
    host.flush();
    host.flush();
    assert_eq!(library.track(ids[0]).expect("track").play_count, 1);
    db.execute_batch("DROP TRIGGER fail_length")
        .expect("drop trigger");
    host.flush();
    let plays = library.plays_since(0);
    let told: Vec<(i64, Option<u64>)> = plays
        .iter()
        .map(|(track, _, listened_ms)| (*track, *listened_ms))
        .collect();
    assert_eq!(told, [(ids[0], Some(5_000)), (ids[1], None)]);
    library.shutdown();
}

/// A session that could not be written (the database refused it for a while) is
/// written by the host itself once it can be, though the player does not save
/// again: the host told it that the session was handed over, and a queue changed
/// while nothing plays is followed by no other save. (It stayed unwritten until the
/// next save, and was lost when the app was ended without one.)
#[test]
fn a_session_that_could_not_be_written_is_written_once_it_can_be() {
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().expect("temp dir");
    let (library, host, ids) = hosted(dir.path(), 3);
    let first = session_of(&ids, Some(2), 100);
    assert!(host.save_session(&first, true));
    host.flush();
    let db = rusqlite::Connection::open(dir.path().join("data/library.db")).expect("db");
    assert_eq!(stored_queue(&db), ids);

    // Writing the queue fails (a trigger stands in for a full disk or a held file).
    db.execute_batch(
        "CREATE TRIGGER fail_queue BEFORE INSERT ON queue \
         BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
    )
    .expect("trigger");
    let second = session_of(&[ids[1], ids[0]], Some(0), 5000);
    host.save_session(&second, true);
    // (Tried, and failed, by the time this returns.)
    host.flush();
    assert_eq!(stored_queue(&db), ids, "the old session, whole");
    db.execute_batch("DROP TRIGGER fail_queue")
        .expect("drop trigger");

    // Nothing more is asked of the host: it writes what it still holds.
    let deadline = Instant::now() + Duration::from_secs(20);
    while stored_queue(&db) != [ids[1], ids[0]] {
        assert!(
            Instant::now() < deadline,
            "the session that could not be written was never written"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(host.load_session(), Some(second));
    library.shutdown();
}

/// The song that was playing is no longer in the queue at the next start (its row
/// went with its track while no save of the session followed): the song that stands
/// in its place begins at its beginning, not where the other one was left off.
#[test]
fn a_song_is_not_begun_where_another_one_was_left_off() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (library, host, ids) = hosted(dir.path(), 4);
    assert!(host.save_session(&session_of(&ids, Some(2), 160_000), true));
    host.flush();
    let db = rusqlite::Connection::open(dir.path().join("data/library.db")).expect("db");
    // An entry before it goes: the song is found by itself, with its place in it.
    db.execute("DELETE FROM queue WHERE item_id = 1", [])
        .expect("drop the first entry");
    let loaded = host.load_session().expect("session");
    let current = loaded.queue.current.expect("a current item");
    assert_eq!(loaded.queue.items[current].track, ids[2]);
    assert_eq!(loaded.position_ms, 160_000);
    // The song itself goes.
    db.execute("DELETE FROM queue WHERE item_id = 3", [])
        .expect("drop the current entry");
    let loaded = host.load_session().expect("session");
    assert_eq!(loaded.queue.items.len(), 2);
    assert_eq!(loaded.position_ms, 0, "another song: from its beginning");
    library.shutdown();
}

/// A session that cannot be read at the start (the database did not answer) is not
/// taken for none: the player begins with nothing, and what it saves as it quits,
/// its empty queue, is not written over the session that is stored, which is read
/// at the next start. A queue the listener makes in such a run is saved like any.
#[test]
fn a_session_that_could_not_be_read_is_not_written_over_with_nothing() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (library, host, ids) = hosted(dir.path(), 3);
    let stored = session_of(&ids, Some(1), 42_000);
    assert!(host.save_session(&stored, true));
    drop(host);
    let db = rusqlite::Connection::open(dir.path().join("data/library.db")).expect("db");
    let nothing = session_of(&[], None, 0);

    for makes_a_queue in [false, true] {
        // The next start: the queue cannot be read (its table is away for a moment).
        let host = LibraryHost::new(library.clone(), || {});
        db.execute_batch("ALTER TABLE queue RENAME TO queue_away")
            .expect("away");
        let started = host.load_session();
        db.execute_batch("ALTER TABLE queue_away RENAME TO queue")
            .expect("back");
        assert_eq!(
            started.map(|session| session.queue.items),
            None,
            "not read: the player begins with nothing"
        );
        // The player saves what it has, now and then and as the app quits.
        assert!(host.save_session(&nothing, true));
        assert!(host.save_session(&nothing, false));
        if makes_a_queue {
            let own = session_of(&[ids[2]], Some(0), 7);
            assert!(host.save_session(&own, true));
            drop(host);
            let host = LibraryHost::new(library.clone(), || {});
            assert_eq!(host.load_session(), Some(own), "the listener's own queue");
            // (And from then on an empty queue is the listener's too.)
            assert!(host.save_session(&nothing, true));
            let emptied = host.load_session().expect("a session");
            assert!(emptied.queue.items.is_empty());
        } else {
            drop(host);
            let host = LibraryHost::new(library.clone(), || {});
            assert_eq!(
                host.load_session(),
                Some(stored.clone()),
                "what was stored is still there at the next start"
            );
        }
    }
    library.shutdown();
}

/// What the player says of a song whose row was taken into another while it played
/// (its folder left the library and the same file is in another folder; the player
/// still names the song by the id it began under) is written for the song it is now:
/// the play is counted, how long it was listened to is noted with that play, and the
/// place left off in it is kept, and forgotten, where the song is now.
#[test]
fn what_the_player_says_of_a_song_taken_into_another_is_written_for_that_one() {
    use std::time::Duration;
    let dir = tempfile::tempdir().expect("temp dir");
    let (old, new) = (dir.path().join("old"), dir.path().join("new"));
    for folder in [&old, &new] {
        std::fs::create_dir_all(folder).expect("music dir");
    }
    write_wav(&old.join("song.wav"), 8000);
    std::fs::copy(old.join("song.wav"), new.join("song.wav")).expect("copy");
    let library = open(dir.path());
    let old_root = library.add_folder(&old).expect("add folder");
    assert!(library.wait_for_scan(Duration::from_secs(30)));
    library.add_folder(&new).expect("add folder");
    assert!(library.wait_for_scan(Duration::from_secs(30)));
    let at = |path: &Path| {
        let snapshot = library.snapshot();
        let track = snapshot.tracks.iter().find(|t| t.path == path);
        track.expect("scanned").id
    };
    let (gone, keep) = (at(&old.join("song.wav")), at(&new.join("song.wav")));
    let host = LibraryHost::new(library.clone(), || {});
    // The song plays: it is in the queue, and half heard.
    let session = Session {
        queue: QueueState {
            items: vec![QueueItem { id: 1, track: gone }],
            current: Some(0),
            shuffle: false,
            repeat: RepeatMode::Off,
            unshuffled: Vec::new(),
        },
        position_ms: 300,
        volume: 0.5,
    };
    assert!(host.save_session(&session, true));
    host.flush();

    library.remove_folder(old_root).expect("folder removed");
    assert!(
        library.track(gone).is_none(),
        "the row went with its folder"
    );
    assert_eq!(host.merged_into(gone), Some(keep), "into the same file's");

    host.record_play(gone);
    host.record_listened(gone, 5_000);
    host.set_resume_point(gone, Some(90_000));
    host.flush();
    assert_eq!(library.track(keep).expect("kept").play_count, 1);
    let plays = library.plays_since(0);
    assert_eq!(plays.len(), 1, "{plays:?}");
    assert_eq!((plays[0].0, plays[0].2), (keep, Some(5_000)));
    assert_eq!(library.recent_plays(10), vec![keep]);
    assert_eq!(library.resume_point(keep), Some(90_000));
    assert_eq!(host.resume_point(keep), Some(90_000));
    // Told again as the play goes on, and heard to its end.
    host.record_listened(gone, 7_000);
    host.set_resume_point(gone, None);
    host.flush();
    assert_eq!(library.plays_since(0)[0].2, Some(7_000));
    assert_eq!(library.resume_point(keep), None);
    assert_eq!(host.resume_point(keep), None);
    library.shutdown();
}

/// Two rows of one file, each with a place left off in it, become one row while
/// the app runs. The database keeps the place that was saved later; the player is
/// told the same one, whichever of the two rows it was saved under, and what it
/// saves from there on is that song's.
#[test]
fn of_two_places_left_off_the_player_is_told_the_later_one() {
    use std::time::Duration;
    // (`kept_is_later`: which of the two rows holds the place saved last.)
    for kept_is_later in [false, true] {
        let dir = tempfile::tempdir().expect("temp dir");
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        for folder in [&old, &new] {
            std::fs::create_dir_all(folder).expect("music dir");
        }
        write_wav(&old.join("song.wav"), 8000);
        std::fs::copy(old.join("song.wav"), new.join("song.wav")).expect("copy");
        let library = open(dir.path());
        let old_root = library.add_folder(&old).expect("add folder");
        assert!(library.wait_for_scan(Duration::from_secs(30)));
        library.add_folder(&new).expect("add folder");
        assert!(library.wait_for_scan(Duration::from_secs(30)));
        let at = |path: &Path| {
            let snapshot = library.snapshot();
            let track = snapshot.tracks.iter().find(|t| t.path == path);
            track.expect("scanned").id
        };
        let (gone, keep) = (at(&old.join("song.wav")), at(&new.join("song.wav")));
        // (A song the listener marked is handed to the same file elsewhere when its
        // folder goes.)
        library.set_favorite(&[gone], true).expect("a favourite");
        // The places as earlier runs left them: an hour apart.
        let (gone_saved, keep_saved) = if kept_is_later {
            (1_700_000_000, 1_700_003_600)
        } else {
            (1_700_003_600, 1_700_000_000)
        };
        {
            let db = rusqlite::Connection::open(dir.path().join("data/library.db")).expect("db");
            for (track, position, saved) in
                [(gone, 2_400_000, gone_saved), (keep, 600_000, keep_saved)]
            {
                db.execute(
                    "INSERT INTO resume_points (track_id, position_ms, saved_at) VALUES (?1, ?2, ?3)",
                    rusqlite::params![track, position, saved],
                )
                .expect("a place");
            }
        }
        let host = LibraryHost::new(library.clone(), || {});
        assert_eq!(host.resume_point(gone), Some(2_400_000));
        assert_eq!(host.resume_point(keep), Some(600_000));

        library.remove_folder(old_root).expect("folder removed");
        assert_eq!(host.merged_into(gone), Some(keep), "into the same file's");
        let later = if kept_is_later { 600_000 } else { 2_400_000 };
        assert_eq!(library.resume_point(keep), Some(later));
        assert_eq!(
            host.resume_point(keep),
            Some(later),
            "kept row saved later: {kept_is_later}"
        );
        assert_eq!(host.resume_point(gone), Some(later), "under its old id too");

        // The play goes on from there: one place, the song's.
        host.set_resume_point(gone, Some(2_500_000));
        host.flush();
        assert_eq!(host.resume_point(keep), Some(2_500_000));
        assert_eq!(library.resume_point(keep), Some(2_500_000));
        host.set_resume_point(keep, None);
        host.flush();
        assert_eq!(host.resume_point(keep), None);
        assert_eq!(host.resume_point(gone), None);
        assert_eq!(library.resume_point(keep), None);
        library.shutdown();
    }
}

/// A session written before the shuffled order had a place of its own keeps that
/// order when it is read, and after it is saved again.
#[test]
fn a_session_of_an_earlier_version_keeps_its_shuffled_order() {
    let dir = tempfile::tempdir().expect("temp dir");
    let music = dir.path().join("music");
    std::fs::create_dir_all(&music).expect("music dir");
    for name in ["a.wav", "b.wav"] {
        write_wav(&music.join(name), 4000);
    }
    let library = open(dir.path());
    let ids = library.import_files(&[music.join("a.wav"), music.join("b.wav")]);
    let host = LibraryHost::new(library.clone(), || {});
    let session = Session {
        queue: QueueState {
            items: vec![
                QueueItem {
                    id: 1,
                    track: ids[1],
                },
                QueueItem {
                    id: 2,
                    track: ids[0],
                },
            ],
            current: Some(1),
            shuffle: true,
            repeat: RepeatMode::Off,
            unshuffled: vec![2, 1],
        },
        position_ms: 0,
        volume: 0.5,
    };
    assert!(host.save_session(&session, true));
    host.flush();
    // As an earlier version wrote it: the order in the session's own value.
    let db = rusqlite::Connection::open(dir.path().join("data/library.db")).expect("db");
    db.execute_batch(
        "DELETE FROM kv WHERE key = 'playback_shuffle_order'; \
         UPDATE kv SET value = '{\"current\":1,\"shuffle\":true,\"repeat\":\"Off\",\
         \"unshuffled\":[2,1],\"position_ms\":0,\"volume\":0.5}' \
         WHERE key = 'playback_session';",
    )
    .expect("old form");
    assert_eq!(
        host.load_session().expect("session").queue.unshuffled,
        vec![2, 1]
    );
    let mut later = session.clone();
    later.position_ms = 5000;
    assert!(host.save_session(&later, false));
    assert_eq!(
        host.load_session().expect("session").queue.unshuffled,
        vec![2, 1]
    );
    library.shutdown();
}

/// Quitting waits for the player thread, but not for ever.
#[test]
fn quitting_does_not_wait_for_a_thread_that_never_ends() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    // A thread that ends in time is joined.
    let quick = std::thread::spawn(|| std::thread::sleep(Duration::from_millis(30)));
    assert!(oneum::app::join_within(quick, Duration::from_secs(5)));
    // One that does not is given up on after the patience runs out, not earlier.
    let release = Arc::new(AtomicBool::new(false));
    let flag = release.clone();
    let stuck = std::thread::spawn(move || {
        while !flag.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let started = Instant::now();
    assert!(!oneum::app::join_within(stuck, Duration::from_millis(200)));
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_millis(200) && waited < Duration::from_secs(2),
        "waited {waited:?}"
    );
    release.store(true, Ordering::Relaxed);
}

/// What the app measured for an untagged file is what the player levels it with.
#[test]
fn the_player_is_given_measured_loudness() {
    let dir = tempfile::tempdir().expect("temp dir");
    let music = dir.path().join("music");
    std::fs::create_dir_all(&music).expect("music dir");
    write_wav(&music.join("untagged.wav"), 16_000);
    let library = open(dir.path());
    let ids = library.import_files(&[music.join("untagged.wav")]);
    let host = LibraryHost::new(library.clone(), || {});
    let before = host.track(ids[0]).expect("track resolves").replaygain;
    assert_eq!(before.track_gain_db, None);

    assert!(library.measure_loudness());
    assert!(library.wait_for_loudness(std::time::Duration::from_secs(30)));
    let after = host.track(ids[0]).expect("track resolves").replaygain;
    let gain = after.track_gain_db.expect("a measured gain");
    assert!(gain.is_finite() && gain.abs() < 30.0, "{gain}");
    assert!(
        after
            .track_peak
            .is_some_and(|peak| peak > 0.0 && peak <= 1.0)
    );
}

fn server_track(url: &str, title: &str) -> oneum::library::remote::RemoteTrack {
    oneum::library::remote::RemoteTrack {
        url: url.to_owned(),
        server: "거실 NAS".to_owned(),
        title: title.to_owned(),
        artist: "누군가".to_owned(),
        album_artist: "누군가".to_owned(),
        album: "어떤 앨범".to_owned(),
        track_no: Some(3),
        genre: String::new(),
        duration_ms: 61_000,
        container: "flac".to_owned(),
        sample_rate: 96_000,
        channels: 2,
        bit_depth: Some(24),
        file_size: 12_345,
        // No cover: nothing is fetched (there is no server).
        art_url: None,
    }
}

/// Tracks of a media server are kept apart from the library, under negative ids, for
/// as long as the queue names them.
#[test]
fn a_queue_with_tracks_of_a_media_server_survives_a_restart() {
    let dir = tempfile::tempdir().expect("temp dir");
    let music = dir.path().join("music");
    std::fs::create_dir_all(&music).expect("music dir");
    write_wav(&music.join("하나.wav"), 4000);

    let library = open(dir.path());
    let local = library.import_files(&[music.join("하나.wav")])[0];
    let first = "http://127.0.0.1:9/media/1.flac";
    let added = library.add_remote(&[
        server_track(first, "첫 곡"),
        server_track("http://127.0.0.1:9/media/2.flac", "둘째 곡"),
        // Not an address the app follows: left out.
        server_track("ftp://127.0.0.1/3.flac", "셋째"),
        server_track("http://127.0.0.1:9/media/4.flac", "대기열에 넣지 않은 곡"),
    ]);
    // (Each is told of at its own place: the one that was left out has none.)
    assert_eq!(added.len(), 4);
    assert_eq!(added[2], None);
    let remote: Vec<i64> = added.into_iter().flatten().collect();
    assert_eq!(remote.len(), 3);
    assert!(remote.iter().all(|id| *id < 0), "{remote:?}");
    assert_eq!(
        library.add_remote(&[server_track(first, "첫 곡 (새 제목)")]),
        vec![Some(remote[0])],
        "the same address is the same track"
    );
    // Not part of the library: its lists do not have them, and what belongs to the
    // library is not done to them.
    assert_eq!(library.snapshot().len(), 1);
    library.set_favorite(&[remote[0]], true).expect("ignored");
    library.record_play(remote[0]);
    assert!(library.recent_plays(10).is_empty());

    let host = LibraryHost::new(library.clone(), || {});
    let playable = host.track(remote[0]).expect("a server's track resolves");
    assert_eq!(playable.path, Path::new(first));
    assert!(playable.available);
    assert_eq!(playable.duration_ms, 61_000);
    assert_eq!(playable.sample_rate, 96_000);
    assert_eq!(library.track(remote[0]).unwrap().title, "첫 곡 (새 제목)");
    assert_eq!(
        library.remote_server(remote[1]).as_deref(),
        Some("거실 NAS")
    );

    let session = Session {
        queue: QueueState {
            items: vec![
                QueueItem {
                    id: 1,
                    track: remote[0],
                },
                QueueItem {
                    id: 2,
                    track: local,
                },
                QueueItem {
                    id: 3,
                    track: remote[1],
                },
            ],
            current: Some(0),
            shuffle: false,
            repeat: RepeatMode::Off,
            unshuffled: vec![1, 2, 3],
        },
        position_ms: 5,
        volume: 0.0,
    };
    assert!(host.save_session(&session, true));
    drop(host);
    library.shutdown();
    drop(library);

    let library = open(dir.path());
    let host = LibraryHost::new(library.clone(), || {});
    assert_eq!(host.load_session(), Some(session), "the order is kept");
    let kept = library.remote_tracks();
    assert_eq!(kept.len(), 2, "what the queue does not name is forgotten");
    assert_eq!(kept[&remote[1]].title, "둘째 곡");
    assert_eq!(kept[&remote[1]].bit_depth, Some(24));
    assert!(library.track(remote[2]).is_none());
}

/// Tracks of a server that the database did not take in the end (the write of all of
/// them failed as it was finished) are not told of as kept. Their numbers are given
/// out again, to the next tracks that are kept: told of, they would be in the queue,
/// and the queue would play those other tracks in their places.
#[test]
fn a_servers_tracks_that_were_not_kept_in_the_end_are_not_told_of() {
    let dir = tempfile::tempdir().expect("temp dir");
    let library = open(dir.path());
    let address = |n: u32| format!("http://127.0.0.1:9/media/{n}.flac");
    let track = |n: u32| server_track(&address(n), &format!("곡 {n}"));
    let known = library.add_remote(&[track(1)]);
    let known: Vec<i64> = known.into_iter().flatten().collect();
    assert_eq!(known.len(), 1);

    // The database takes every row and refuses them together at the end (a rule
    // that is looked at when the transaction is finished stands in for a full disk).
    let db = rusqlite::Connection::open(dir.path().join("data/library.db")).expect("db");
    db.execute_batch(
        "CREATE TABLE trap (x INTEGER REFERENCES remote_tracks(id) \
             DEFERRABLE INITIALLY DEFERRED); \
         CREATE TRIGGER spring AFTER INSERT ON remote_tracks \
         BEGIN INSERT INTO trap VALUES (-1); END;",
    )
    .expect("trap");
    let refused = library.add_remote(&[track(1), track(2), track(3)]);
    db.execute_batch("DROP TRIGGER spring; DROP TABLE trap;")
        .expect("no trap");
    assert_eq!(
        library.remote_tracks().len(),
        1,
        "only what the database holds is kept"
    );

    assert_eq!(
        refused,
        [Some(known[0]), None, None],
        "what was kept before is kept still; the others are not told of"
    );
    let later: Vec<i64> = library
        .add_remote(&[track(4), track(5)])
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(later.len(), 2);
    // Whatever was told of a track is that track, then and afterwards.
    let names = |ids: &[i64], numbers: &[u32]| {
        for (id, n) in ids.iter().zip(numbers) {
            let track = library
                .track(*id)
                .expect("a track that was told of is kept");
            assert_eq!(track.path, Path::new(&address(*n)), "id {id}");
        }
    };
    names(&known, &[1]);
    names(&later, &[4, 5]);
    assert!(!later.contains(&known[0]));
}

/// A cover is asked for once per address, however often its tracks are added while
/// it is on its way, and every track that waited for it gets it.
#[test]
fn a_servers_cover_is_fetched_once_for_all_who_wait_for_it() {
    use net_support::{HttpServer, Reply, response};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().expect("temp dir");
    let library = open(dir.path());
    let picture = {
        let image =
            image::RgbImage::from_fn(32, 32, |x, y| image::Rgb([x as u8 * 8, y as u8 * 8, 90]));
        let mut bytes = std::io::Cursor::new(Vec::new());
        image
            .write_to(&mut bytes, image::ImageFormat::Png)
            .expect("a picture");
        bytes.into_inner()
    };
    let asked = Arc::new(AtomicUsize::new(0));
    let server = {
        let asked = asked.clone();
        HttpServer::start(move |_| {
            asked.fetch_add(1, Ordering::SeqCst);
            // (Slow enough for the tracks to be added again meanwhile.)
            std::thread::sleep(std::time::Duration::from_millis(200));
            Reply::Bytes(response(
                200,
                "OK",
                &[("Content-Type", "image/png")],
                &picture,
            ))
        })
    };
    let track = |n: u32| oneum::library::remote::RemoteTrack {
        art_url: Some(server.url("/cover.png")),
        ..server_track(&format!("http://127.0.0.1:9/media/{n}.flac"), "곡")
    };
    let first = library.add_remote(&[track(1), track(2)]);
    let again = library.add_remote(&[track(1), track(2), track(3)]);
    assert_eq!(first, again[..2]);
    let again: Vec<i64> = again.into_iter().flatten().collect();
    assert_eq!(again.len(), 3);
    let started = std::time::Instant::now();
    let with_cover = || {
        again
            .iter()
            .filter(|id| library.track(**id).is_some_and(|t| t.art_id.is_some()))
            .count()
    };
    while with_cover() < 3 && started.elapsed() < std::time::Duration::from_secs(10) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(with_cover(), 3, "every track that waited has the cover");
    assert_eq!(asked.load(Ordering::SeqCst), 1, "asked for once");
    // Added once more, with the cover there: nothing is asked for.
    library.add_remote(&[track(1), track(2), track(3)]);
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}

/// The cache of covers is the system's to clear and is trimmed when it grows. A
/// server's cover whose file has gone is fetched again from where it came: when it is
/// shown, and when its tracks are added again. Not otherwise, and once for all the
/// addresses a server gives the same picture under (one per track is common).
#[test]
fn a_servers_cover_that_left_the_cache_is_fetched_again_when_it_is_asked_for() {
    use net_support::{HttpServer, Reply, response};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().expect("temp dir");
    let library = open(dir.path());
    let picture = {
        let image =
            image::RgbImage::from_fn(32, 32, |x, y| image::Rgb([x as u8 * 8, 90, y as u8 * 8]));
        let mut bytes = std::io::Cursor::new(Vec::new());
        image
            .write_to(&mut bytes, image::ImageFormat::Png)
            .expect("a picture");
        bytes.into_inner()
    };
    let asked = Arc::new(AtomicUsize::new(0));
    let server = {
        let asked = asked.clone();
        HttpServer::start(move |_| {
            asked.fetch_add(1, Ordering::SeqCst);
            Reply::Bytes(response(
                200,
                "OK",
                &[("Content-Type", "image/png")],
                &picture,
            ))
        })
    };
    // Three tracks of one album: the server names the cover by an address per track.
    let track = |n: u32| oneum::library::remote::RemoteTrack {
        art_url: Some(server.url(&format!("/cover/{n}.png"))),
        ..server_track(&format!("http://127.0.0.1:9/media/{n}.flac"), "곡")
    };
    let tracks = [track(1), track(2), track(3)];
    let wait = |what: &str, done: &dyn Fn() -> bool| {
        let started = Instant::now();
        while !done() {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "waited for {what}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let ids: Vec<i64> = library.add_remote(&tracks).into_iter().flatten().collect();
    assert_eq!(ids.len(), 3);
    let cover_of = |id: i64| library.track(id).and_then(|track| track.art_id.clone());
    wait("the covers", &|| {
        ids.iter().all(|id| cover_of(*id).is_some())
    });
    assert_eq!(asked.load(Ordering::SeqCst), 3, "each address once");
    let cover = cover_of(ids[0]).expect("a cover");
    assert!(
        ids.iter()
            .all(|id| cover_of(*id).as_deref() == Some(&*cover))
    );
    let shown = || library.load_art_rgba(&cover, 64).is_some();
    assert!(shown());

    // The file goes. Nothing is fetched until the cover is asked for.
    let lose = || std::fs::remove_file(library.art_path(&cover)).expect("the cover's file");
    lose();
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(asked.load(Ordering::SeqCst), 3);
    // Shown: it is not there, and comes from the server again, asked for once
    // (the first address gives the picture all three tracks have).
    let generation = library.art_generation();
    assert!(!shown());
    wait("the cover to be fetched again", &|| {
        library.art_generation() > generation
    });
    assert!(shown());
    wait("the fetching to end", &|| asked.load(Ordering::SeqCst) >= 4);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(asked.load(Ordering::SeqCst), 4);
    assert!(
        ids.iter()
            .all(|id| cover_of(*id).as_deref() == Some(&*cover))
    );

    // Gone again, later in the same run: shown again, it is fetched again.
    lose();
    let generation = library.art_generation();
    assert!(!shown());
    wait("the cover to be fetched once more", &|| {
        library.art_generation() > generation
    });
    assert!(shown());
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(asked.load(Ordering::SeqCst), 5);

    // Gone, and its tracks are added again (queued again from the server's page):
    // the cover they had is not taken for there while its file is not, and is
    // fetched again, once for the three.
    lose();
    let again: Vec<i64> = library.add_remote(&tracks).into_iter().flatten().collect();
    assert_eq!(again, ids);
    wait("the cover of the tracks added again", &|| {
        library.art_path(&cover).is_file()
    });
    assert!(shown());
    assert!(
        ids.iter()
            .all(|id| cover_of(*id).as_deref() == Some(&*cover))
    );
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(asked.load(Ordering::SeqCst), 6);
    // Added once more with the cover there: nothing is asked for.
    let before = asked.load(Ordering::SeqCst);
    library.add_remote(&tracks);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(asked.load(Ordering::SeqCst), before);
}

/// A session written by another version, with a value this one cannot read (a repeat
/// mode it does not know, a number written as text), is read with that value at its
/// default and the rest as it was: the stored queue is kept, not taken for none and
/// written over with an empty one. Not even read as an object, the queue is kept.
#[test]
fn a_session_of_another_version_keeps_its_queue() {
    let dir = tempfile::tempdir().expect("temp dir");
    let music = dir.path().join("music");
    std::fs::create_dir_all(&music).expect("music dir");
    for name in ["a.wav", "b.wav"] {
        write_wav(&music.join(name), 4000);
    }
    let library = open(dir.path());
    let ids = library.import_files(&[music.join("a.wav"), music.join("b.wav")]);
    let host = LibraryHost::new(library.clone(), || {});
    let session = Session {
        queue: QueueState {
            items: ids
                .iter()
                .enumerate()
                .map(|(i, &track)| QueueItem {
                    id: i as u64 + 1,
                    track,
                })
                .collect(),
            current: Some(1),
            shuffle: false,
            repeat: RepeatMode::All,
            unshuffled: Vec::new(),
        },
        position_ms: 3000,
        volume: 0.5,
    };
    assert!(host.save_session(&session, true));
    host.flush();
    library.kv_set(
        "playback_session",
        r#"{"current":1,"current_item":2,"repeat":"Sometimes","position_ms":"3000","volume":0.5,"new_field":true}"#,
    );
    let loaded = host.load_session().expect("read");
    assert_eq!(loaded.queue.items, session.queue.items);
    assert_eq!(loaded.queue.current, Some(1));
    assert_eq!(loaded.queue.repeat, RepeatMode::Off);
    assert_eq!(loaded.position_ms, 0);
    assert_eq!(loaded.volume, 0.5);

    library.kv_set("playback_session", "not what this version writes");
    let loaded = host.load_session().expect("the queue is still read");
    assert_eq!(loaded.queue.items, session.queue.items);
    library.shutdown();
}
