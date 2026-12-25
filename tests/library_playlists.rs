//! Playlists, M3U8 import/export, favourites, history, queue and key-value persistence.
#[path = "library_support.rs"]
mod support;

use oneum::library::{Library, LibraryError};
use oneum::model::TrackId;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use support::*;

/// A library with five scanned tracks; returns their ids in title order (T1..T5).
fn library_with_tracks(env: &TestEnv) -> (Arc<Library>, Vec<TrackId>) {
    for i in 1..=5u32 {
        write_tagged_wav(
            &env.music().join(format!("앨범/곡 {i}.wav")),
            200 + i * 100,
            &format!("T{i}"),
            "아이유",
            "앨범",
        );
    }
    let (library, _) = env.open_scanned();
    let snapshot = library.snapshot();
    let mut tracks: Vec<_> = snapshot.tracks.iter().collect();
    tracks.sort_by(|a, b| a.title.cmp(&b.title));
    let ids = tracks.iter().map(|t| t.id).collect();
    (library, ids)
}

fn track_ids(library: &Library, playlist: i64) -> Vec<TrackId> {
    library
        .playlist_items(playlist)
        .iter()
        .map(|item| item.track_id)
        .collect()
}

#[test]
fn playlist_crud() {
    let env = TestEnv::new();
    let (library, ids) = library_with_tracks(&env);
    let generation = library.playlists_generation();
    assert!(library.playlists().is_empty());

    assert!(matches!(
        library.create_playlist(""),
        Err(LibraryError::InvalidName)
    ));
    assert!(matches!(
        library.create_playlist("  \t "),
        Err(LibraryError::InvalidName)
    ));
    let first = library.create_playlist("  드라이브 🚗  ").unwrap();
    let second = library.create_playlist("드라이브 🚗").unwrap();
    assert_ne!(first, second, "duplicate names are allowed");
    assert!(library.playlists_generation() > generation);
    let lists = library.playlists();
    assert_eq!(lists.len(), 2);
    assert_eq!(lists[0].name, "드라이브 🚗", "the name is trimmed");
    assert_eq!((lists[0].id, lists[0].item_count), (first, 0));

    // Items keep their order and may repeat; unknown track ids are skipped.
    library
        .add_to_playlist(first, &[ids[2], ids[0], ids[2], 987_654, ids[4]])
        .unwrap();
    assert_eq!(track_ids(&library, first), [ids[2], ids[0], ids[2], ids[4]]);
    let items = library.playlist_items(first);
    let unique: std::collections::HashSet<i64> = items.iter().map(|i| i.item_id).collect();
    assert_eq!(unique.len(), 4, "every entry has its own item id");
    library.add_to_playlist(first, &[ids[1]]).unwrap();
    assert_eq!(
        track_ids(&library, first),
        [ids[2], ids[0], ids[2], ids[4], ids[1]]
    );
    assert_eq!(library.playlists()[0].item_count, 5);
    assert!(library.playlist_items(second).is_empty());

    // Removing one of the two entries of the same track leaves the other.
    let generation = library.playlists_generation();
    library
        .remove_playlist_items(first, &[items[0].item_id])
        .unwrap();
    assert_eq!(track_ids(&library, first), [ids[0], ids[2], ids[4], ids[1]]);
    assert!(library.playlists_generation() > generation);
    // Item ids of another playlist are not affected.
    library.add_to_playlist(second, &[ids[3]]).unwrap();
    let foreign = library.playlist_items(second)[0].item_id;
    library.remove_playlist_items(first, &[foreign]).unwrap();
    assert_eq!(library.playlist_items(second).len(), 1);

    library.rename_playlist(first, " 새 이름 ").unwrap();
    assert_eq!(library.playlists()[0].name, "새 이름");
    assert!(matches!(
        library.rename_playlist(first, " "),
        Err(LibraryError::InvalidName)
    ));

    // Unknown playlists.
    assert!(matches!(
        library.rename_playlist(999, "x"),
        Err(LibraryError::NotFound)
    ));
    assert!(matches!(
        library.delete_playlist(999),
        Err(LibraryError::NotFound)
    ));
    assert!(matches!(
        library.add_to_playlist(999, &ids),
        Err(LibraryError::NotFound)
    ));
    assert!(matches!(
        library.remove_playlist_items(999, &[1]),
        Err(LibraryError::NotFound)
    ));
    assert!(matches!(
        library.move_playlist_items(999, &[1], 0),
        Err(LibraryError::NotFound)
    ));
    assert!(library.playlist_items(999).is_empty());

    // Everything is persistent.
    drop(library);
    let library = env.open();
    assert_eq!(library.playlists().len(), 2);
    assert_eq!(track_ids(&library, first), [ids[0], ids[2], ids[4], ids[1]]);

    library.delete_playlist(first).unwrap();
    assert_eq!(library.playlists().len(), 1);
    assert!(library.playlist_items(first).is_empty());
    // Deleting a playlist does not delete tracks.
    assert_eq!(library.snapshot().len(), 5);
}

#[test]
fn moving_playlist_items() {
    let env = TestEnv::new();
    let (library, ids) = library_with_tracks(&env);
    let playlist = library.create_playlist("order").unwrap();
    library.add_to_playlist(playlist, &ids).unwrap();
    let item = |index: usize| library.playlist_items(playlist)[index].item_id;
    let order = |library: &Library| -> Vec<usize> {
        track_ids(library, playlist)
            .iter()
            .map(|id| ids.iter().position(|x| x == id).unwrap() + 1)
            .collect()
    };
    assert_eq!(order(&library), [1, 2, 3, 4, 5]);

    // One item down: T1 lands at index 2 of [2,3,4,5].
    library
        .move_playlist_items(playlist, &[item(0)], 2)
        .unwrap();
    assert_eq!(order(&library), [2, 3, 1, 4, 5]);
    // One item to the front.
    library
        .move_playlist_items(playlist, &[item(4)], 0)
        .unwrap();
    assert_eq!(order(&library), [5, 2, 3, 1, 4]);
    // Several items keep their relative order in the list, whatever order they are
    // named in: moving {T4, T2} to the front gives T2, T4.
    library
        .move_playlist_items(playlist, &[item(4), item(1)], 0)
        .unwrap();
    assert_eq!(order(&library), [2, 4, 5, 3, 1]);
    // An index past the end appends.
    library
        .move_playlist_items(playlist, &[item(0), item(2)], 99)
        .unwrap();
    assert_eq!(order(&library), [4, 3, 1, 2, 5]);
    // Into the middle: [4,1,5] with {3,2} inserted at index 1.
    library
        .move_playlist_items(playlist, &[item(1), item(3)], 1)
        .unwrap();
    assert_eq!(order(&library), [4, 3, 2, 1, 5]);
    // Unknown item ids and an empty selection change nothing.
    let generation = library.playlists_generation();
    library
        .move_playlist_items(playlist, &[123_456], 0)
        .unwrap();
    library.move_playlist_items(playlist, &[], 0).unwrap();
    assert_eq!(order(&library), [4, 3, 2, 1, 5]);
    assert_eq!(library.playlists_generation(), generation);

    // The order is what gets stored.
    drop(library);
    let library = env.open();
    assert_eq!(order(&library), [4, 3, 2, 1, 5]);
}

#[test]
fn deleting_tracks_cascades_to_playlists_history_and_queue() {
    let env = TestEnv::new();
    let (library, ids) = library_with_tracks(&env);
    let playlist = library.create_playlist("p").unwrap();
    library
        .add_to_playlist(playlist, &[ids[0], ids[1], ids[0], ids[2]])
        .unwrap();
    library.record_play(ids[0]);
    library.record_play(ids[1]);
    assert!(library.save_session(
        Some(&[(10, ids[0]), (11, ids[1]), (12, ids[0])][..]),
        &[("test_session", "{}")]
    ));
    let generation = library.playlists_generation();

    library.remove_tracks(&[ids[0]]).unwrap();
    assert_eq!(track_ids(&library, playlist), [ids[1], ids[2]]);
    assert!(library.playlists_generation() > generation);
    assert_eq!(library.recent_plays(10), [ids[1]]);
    assert_eq!(library.load_queue(), [(11, ids[1])]);
    assert_eq!(library.snapshot().len(), 4);
    assert!(library.snapshot().get(ids[0]).is_none());
}

/// Songs that cannot be taken out of the library (the database cannot be written) are
/// told of, and all of them are there as they were: the listener is told, not left
/// with a dialog that closed and songs that stayed.
#[test]
fn songs_that_cannot_be_removed_stay_and_are_told_of() {
    let env = TestEnv::new();
    let (library, ids) = library_with_tracks(&env);
    let playlist = library.create_playlist("p").unwrap();
    library.add_to_playlist(playlist, &ids).unwrap();
    let removals = library.removals();
    // (A trigger stands in for a full disk or a held file: the second song's.)
    let db = rusqlite::Connection::open(env.paths().data_dir.join("library.db")).unwrap();
    db.execute_batch(&format!(
        "CREATE TRIGGER fail_removal BEFORE DELETE ON tracks WHEN OLD.id = {} \
         BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
        ids[1]
    ))
    .unwrap();
    assert!(matches!(
        library.remove_tracks(&ids[..2]),
        Err(LibraryError::Db(_))
    ));
    assert_eq!(library.snapshot().len(), ids.len());
    assert!(library.track(ids[0]).is_some() && library.track(ids[1]).is_some());
    assert_eq!(track_ids(&library, playlist), ids);
    assert_eq!(library.removals(), removals);
    assert_eq!(library.removed_count(), 0);

    db.execute_batch("DROP TRIGGER fail_removal").unwrap();
    library.remove_tracks(&ids[..2]).unwrap();
    assert_eq!(library.snapshot().len(), ids.len() - 2);
    assert_eq!(library.removed_count(), 2);
}

/// The count the app uses to decide whether the play queue must be checked again: it
/// moves when tracks leave the library, not on the many other notifications.
#[test]
fn only_removals_move_the_removal_count() {
    let env = TestEnv::new();
    let (library, ids) = library_with_tracks(&env);
    let start = library.removals();
    library.set_favorite(&[ids[0]], true).unwrap();
    library.record_play(ids[1]);
    let playlist = library.create_playlist("mix").unwrap();
    library.add_to_playlist(playlist, &ids).unwrap();
    library.rescan();
    assert!(library.wait_for_scan(std::time::Duration::from_secs(30)));
    assert_eq!(library.removals(), start, "nothing left the library");
    library.remove_tracks(&[ids[0], ids[1]]).unwrap();
    assert!(library.removals() > start);
}

#[test]
fn favourites_history_and_play_counts() {
    let env = TestEnv::new();
    let (library, ids) = library_with_tracks(&env);
    let notified = Arc::new(AtomicUsize::new(0));
    {
        let notified = Arc::clone(&notified);
        library.set_notifier(Box::new(move || {
            notified.fetch_add(1, Ordering::Relaxed);
        }));
    }

    let generation = library.generation();
    library
        .set_favorite(&[ids[0], ids[3], 424_242], true)
        .unwrap();
    assert!(library.generation() > generation);
    assert!(notified.load(Ordering::Relaxed) > 0);
    let snapshot = library.snapshot();
    assert!(snapshot.get(ids[0]).unwrap().favorite);
    assert!(snapshot.get(ids[3]).unwrap().favorite);
    assert!(!snapshot.get(ids[1]).unwrap().favorite);
    // The index is intact after the cheap update.
    assert_eq!(snapshot.search("t4").len(), 1);
    assert_eq!(snapshot.search("ㅇㅇㅇ").len(), 5);
    library.set_favorite(&[ids[0]], false).unwrap();
    assert!(!library.track(ids[0]).unwrap().favorite);
    assert!(!library.snapshot().get(ids[0]).unwrap().favorite);
    // Setting the value it already has does not publish anything.
    let generation = library.generation();
    library.set_favorite(&[ids[0]], false).unwrap();
    assert_eq!(library.generation(), generation);

    assert!(library.recent_plays(10).is_empty());
    library.record_play(ids[1]);
    library.record_play(ids[2]);
    library.record_play(ids[1]);
    library.record_play(777_777); // unknown ids are ignored
    assert_eq!(
        library.recent_plays(10),
        [ids[1], ids[2]],
        "most recent first, distinct"
    );
    assert_eq!(library.recent_plays(1), [ids[1]]);
    assert!(library.recent_plays(0).is_empty());
    let played = library.snapshot().get(ids[1]).cloned().unwrap();
    assert_eq!(played.play_count, 2);
    assert!(played.last_played_at.is_some());
    assert_eq!(library.snapshot().get(ids[0]).unwrap().play_count, 0);

    drop(snapshot);
    drop(library);
    let library = env.open();
    assert_eq!(library.recent_plays(10), [ids[1], ids[2]]);
    assert_eq!(library.track(ids[1]).unwrap().play_count, 2);
    assert!(library.track(ids[3]).unwrap().favorite);
}

/// The list of what was played last is asked for by the window in a frame: it comes
/// from memory and does not wait for the database, also not while a write is held up
/// (another program has the database locked).
#[test]
fn recent_plays_do_not_wait_for_the_database() {
    let env = TestEnv::new();
    let (library, ids) = library_with_tracks(&env);
    library.record_play(ids[1]);
    library.record_play(ids[0]);
    let other = rusqlite::Connection::open(env.paths().data_dir.join("library.db")).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    // A write that waits for the lock (and holds the library's own connection).
    let writer = {
        let library = library.clone();
        let id = ids[2];
        std::thread::spawn(move || library.record_play(id))
    };
    std::thread::sleep(std::time::Duration::from_millis(300));
    let started = std::time::Instant::now();
    assert_eq!(library.recent_plays(10), [ids[0], ids[1]]);
    assert!(
        started.elapsed() < std::time::Duration::from_millis(500),
        "waited {:?}",
        started.elapsed()
    );
    other.execute_batch("ROLLBACK").unwrap();
    writer.join().unwrap();
    // After a restart the list is read from the history.
    library.shutdown();
    let (reopened, _) = Library::open(env.paths()).unwrap();
    let recent = reopened.recent_plays(10);
    assert_eq!(&recent[recent.len() - 2..], [ids[0], ids[1]]);
}

#[test]
fn kv_and_queue_persistence() {
    let env = TestEnv::new();
    let (library, ids) = library_with_tracks(&env);
    assert_eq!(library.kv_get("player.volume"), None);
    library.kv_set("player.volume", "0.8");
    library.kv_set("player.volume", "0.5");
    library.kv_set("상태", "{\"반복\": \"전체\", \"note\": \"it's\"}");
    library.kv_set("empty", "");
    assert_eq!(library.kv_get("player.volume").as_deref(), Some("0.5"));
    assert_eq!(library.kv_get("empty").as_deref(), Some(""));

    assert!(library.load_queue().is_empty());
    assert!(library.save_session(
        Some(&[(1, ids[0]), (2, ids[1])][..]),
        &[("test_session", "{}")]
    ));
    // Saving replaces the previous queue; the same track may be queued twice and item
    // ids are opaque 64-bit values. Unknown tracks are dropped.
    let queue = [(u64::MAX, ids[4]), (7, ids[4]), (3, 555_555), (0, ids[2])];
    assert!(library.save_session(Some(&queue[..]), &[("test_session", "{}")]));
    assert_eq!(
        library.load_queue(),
        [(u64::MAX, ids[4]), (7, ids[4]), (0, ids[2])]
    );

    drop(library);
    let library = env.open();
    assert_eq!(library.kv_get("player.volume").as_deref(), Some("0.5"));
    assert_eq!(
        library.kv_get("상태").as_deref(),
        Some("{\"반복\": \"전체\", \"note\": \"it's\"}")
    );
    assert_eq!(
        library.load_queue(),
        [(u64::MAX, ids[4]), (7, ids[4]), (0, ids[2])]
    );
    assert!(library.save_session(Some(&[][..]), &[("test_session", "{}")]));
    assert!(library.load_queue().is_empty());
}

#[test]
fn m3u8_export_and_import_round_trip() {
    let env = TestEnv::new();
    let (library, ids) = library_with_tracks(&env);
    let playlist = library.create_playlist("원본").unwrap();
    library
        .add_to_playlist(playlist, &[ids[1], ids[0], ids[1]])
        .unwrap();

    let dest = env.dir.path().join("exports/내 목록.m3u8");
    assert_eq!(library.export_m3u8(playlist, &dest).unwrap(), 3);
    let text = fs::read_to_string(&dest).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "#EXTM3U");
    assert_eq!(lines.len(), 7);
    // Durations: T2 is 400 ms (rounds to 0 s), T1 is 300 ms.
    assert_eq!(lines[1], "#EXTINF:0,아이유 - T2");
    let t2_path = library.track(ids[1]).unwrap().path.clone();
    assert!(t2_path.is_absolute());
    assert_eq!(lines[2], t2_path.to_str().unwrap());
    assert_eq!(lines[3], "#EXTINF:0,아이유 - T1");
    assert!(matches!(
        library.export_m3u8(999, &dest),
        Err(LibraryError::NotFound)
    ));

    let imported = library.import_m3u8(&dest).unwrap();
    assert_eq!(imported.name, "내 목록");
    assert_eq!(imported.matched, 3);
    assert!(imported.missing.is_empty());
    assert_ne!(imported.playlist_id, playlist);
    assert_eq!(
        track_ids(&library, imported.playlist_id),
        [ids[1], ids[0], ids[1]]
    );
    assert_eq!(
        library.snapshot().len(),
        5,
        "known files are not imported twice"
    );
}

/// A file whose name has a line break in it: exported and taken in again, it is the one
/// song it was, not two lines that name nothing.
#[cfg(unix)]
#[test]
fn m3u8_round_trip_keeps_a_name_with_a_line_break() {
    let env = TestEnv::new();
    write_tagged_wav(
        &env.music().join("앨범/첫\n줄.wav"),
        300,
        "Broken",
        "A",
        "B",
    );
    let (library, _) = env.open_scanned();
    let id = library.snapshot().tracks[0].id;
    let playlist = library.create_playlist("줄").unwrap();
    library.add_to_playlist(playlist, &[id]).unwrap();
    let dest = env.dir.path().join("exports/줄.m3u8");
    assert_eq!(library.export_m3u8(playlist, &dest).unwrap(), 1);
    let text = fs::read_to_string(&dest).unwrap();
    assert_eq!(text.lines().count(), 3, "{text:?}");
    assert!(text.contains("%0A"), "{text:?}");
    let imported = library.import_m3u8(&dest).unwrap();
    assert_eq!((imported.matched, imported.missing.len()), (1, 0));
    assert_eq!(track_ids(&library, imported.playlist_id), [id]);
}

#[test]
fn m3u8_import_tolerates_real_world_files() {
    let env = TestEnv::new();
    let (library, ids) = library_with_tracks(&env);
    let music = env.music();
    let path_of = |i: usize| library.track(ids[i]).unwrap().path.clone();

    // A file outside the library that exists on disk: it gets imported.
    let lists = env.dir.path().join("lists");
    write_tagged_wav(
        &lists.join("extra/밖의 곡.wav"),
        250,
        "Outside",
        "Other",
        "Elsewhere",
    );
    // A file that exists but is not audio the library can read.
    fs::write(lists.join("extra/broken.mp3"), noise(2000, 21)).unwrap();

    let file_url = file_url(path_of(2).to_str().unwrap());
    let relative_to_music = "../music/앨범/곡 4.wav";
    let mut text = String::from("\u{feff}#EXTM3U\r\n");
    text.push_str("#EXTINF:1,아이유 - T1\r\n");
    text.push_str(&format!("{}\r\n", path_of(0).display()));
    text.push_str("\r\n   \r\n# a plain comment\r\n");
    text.push_str(&format!("{file_url}\r\n"));
    text.push_str(&format!("{relative_to_music}\r\n"));
    text.push_str("extra/밖의 곡.wav\r\n");
    text.push_str("extra/broken.mp3\r\n");
    text.push_str("extra/없는 파일.flac\r\n");
    text.push_str("http://example.com/stream.mp3\r\n");
    text.push_str(&format!("{}", path_of(0).display())); // no trailing newline
    let list_path = lists.join("섞인 목록.m3u");
    fs::write(&list_path, text).unwrap();
    assert!(music.join("앨범/곡 4.wav").is_file());

    let generation = library.playlists_generation();
    let imported = library.import_m3u8(&list_path).unwrap();
    assert_eq!(imported.name, "섞인 목록");
    assert_eq!(
        imported.missing,
        [
            "extra/broken.mp3",
            "extra/없는 파일.flac",
            "http://example.com/stream.mp3"
        ]
    );
    assert_eq!(imported.matched, 5);
    assert!(library.playlists_generation() > generation);

    let outside = library
        .snapshot()
        .tracks
        .iter()
        .find(|t| t.title == "Outside")
        .cloned()
        .expect("the file outside the library was imported");
    assert_eq!(outside.root_id, None);
    assert_eq!(
        track_ids(&library, imported.playlist_id),
        [ids[0], ids[2], ids[3], outside.id, ids[0]]
    );
    assert_eq!(library.snapshot().len(), 6);

    // A missing playlist file is an I/O error, not a panic or an empty playlist.
    let count = library.playlists().len();
    assert!(matches!(
        library.import_m3u8(&lists.join("nope.m3u8")),
        Err(LibraryError::Io(_))
    ));
    assert_eq!(library.playlists().len(), count);
}

#[test]
fn m3u8_import_matches_paths_across_unicode_normal_forms() {
    use unicode_normalization::UnicodeNormalization;
    let env = TestEnv::new();
    let (library, ids) = library_with_tracks(&env);
    // The library has the path as the file system reported it. Write the playlist with
    // the opposite normal form; the entry must resolve to the existing row.
    let original = library
        .track(ids[0])
        .unwrap()
        .path
        .to_str()
        .unwrap()
        .to_string();
    let nfd: String = original.nfd().collect();
    let nfc: String = original.nfc().collect();
    let other = if original == nfc { nfd } else { nfc };
    assert_ne!(other, original, "the fixture path must contain Hangul");
    let list = env.dir.path().join("forms.m3u8");
    fs::write(&list, format!("#EXTM3U\n{other}\n")).unwrap();

    let imported = library.import_m3u8(&list).unwrap();
    assert_eq!(imported.matched, 1);
    assert_eq!(track_ids(&library, imported.playlist_id), [ids[0]]);
    assert_eq!(
        library.snapshot().len(),
        5,
        "no duplicate row for the same file"
    );
}

#[test]
fn m3u8_import_handles_awkward_names_duplicates_and_many_new_files() {
    let env = TestEnv::new();
    let (library, ids) = library_with_tracks(&env);
    let lists = env.dir.path().join("lists");
    // Names that a careless parser gets wrong: a leading '#', and surrounding spaces.
    write_tagged_wav(&lists.join("#1 Hits/01.wav"), 300, "Hash", "A", "B");
    write_tagged_wav(&lists.join(" padded .wav"), 310, "Padded", "A", "B");
    // Enough new files to need more than one database batch.
    const NEW: usize = 230;
    for i in 0..NEW {
        write_wav(&lists.join(format!("new/n{i:03}.wav")), 100, &[]);
    }

    let mut text: Vec<u8> = Vec::new();
    text.extend_from_slice(b"#EXTM3U\n");
    text.extend_from_slice(b"#1 Hits/01.wav\n");
    text.extend_from_slice(b"# just a remark\n");
    text.extend_from_slice(b" padded .wav\n");
    for i in 0..NEW {
        text.extend_from_slice(format!("#EXTINF:0,n{i}\nnew/n{i:03}.wav\n").as_bytes());
    }
    // The same new file again, and a library track through another spelling of its path.
    text.extend_from_slice(b"new/n000.wav\n");
    let known = library.track(ids[0]).unwrap().path.clone();
    let resolved = fs::canonicalize(&known).unwrap();
    text.extend_from_slice(resolved.to_str().unwrap().as_bytes());
    text.push(b'\n');
    // A name in a legacy encoding (CP949): not valid UTF-8, cannot be resolved.
    text.extend_from_slice(b"new/\xb9\xe3\xc6\xed\xc1\xf6.wav\n");
    let list = lists.join("awkward.m3u");
    fs::write(&list, &text).unwrap();

    let before = library.snapshot().len();
    let imported = library.import_m3u8(&list).unwrap();
    assert_eq!(imported.matched, 2 + NEW + 2);
    assert_eq!(imported.missing.len(), 1, "{:?}", imported.missing);
    assert!(imported.missing[0].starts_with("new/"));
    // (The one line that is not UTF-8 is read as the Korean it is, beside the lines
    // in UTF-8 around it: here the name of no file.)
    assert_eq!(imported.missing[0], "new/밤편지.wav");

    let items = track_ids(&library, imported.playlist_id);
    assert_eq!(items.len(), 2 + NEW + 2);
    let title = |id: TrackId| library.track(id).unwrap().title.clone();
    assert_eq!(title(items[0]), "Hash");
    assert_eq!(title(items[1]), "Padded");
    assert_eq!(title(items[2]), "n000");
    assert_eq!(title(items[2 + NEW - 1]), format!("n{:03}", NEW - 1));
    assert_eq!(items[2 + NEW], items[2], "a file listed twice is one track");
    assert_eq!(
        items[2 + NEW + 1],
        ids[0],
        "known under another spelling of its path"
    );
    assert_eq!(library.snapshot().len(), before + 2 + NEW);
    // The spaces belong to the name.
    assert!(
        library
            .track(items[1])
            .unwrap()
            .path
            .ends_with(" padded .wav")
    );
}

/// A playlist with one entry more than are read from one file: the list has the
/// entries that were read, and the result says that reading stopped there. The
/// entry that was not read is not among those that were not found.
#[test]
fn m3u8_import_tells_when_it_stopped_reading() {
    const MOST: usize = 100_000;
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a.wav"), 1_000, "A", "Artist", "Album");
    let (library, _) = env.open_scanned();
    let lists = env.dir.path().join("lists");
    fs::create_dir_all(&lists).unwrap();
    let line = format!("{}\n", music.join("a.wav").display());

    let exact = lists.join("exact.m3u8");
    fs::write(&exact, format!("#EXTM3U\n{}\n\n", line.repeat(MOST))).unwrap();
    let imported = library.import_m3u8(&exact).unwrap();
    assert_eq!((imported.matched, imported.missing.len()), (MOST, 0));
    assert_eq!(imported.stopped_at, None, "all of it was read");

    let over = lists.join("over.m3u8");
    fs::write(&over, line.repeat(MOST + 1)).unwrap();
    let imported = library.import_m3u8(&over).unwrap();
    assert_eq!((imported.matched, imported.missing.len()), (MOST, 0));
    assert_eq!(imported.stopped_at, Some(MOST));
    assert_eq!(track_ids(&library, imported.playlist_id).len(), MOST);
}

#[test]
fn m3u8_import_refuses_files_too_large_to_be_playlists() {
    let env = TestEnv::new();
    let (library, _) = library_with_tracks(&env);
    let huge = env.dir.path().join("huge.m3u8");
    {
        use std::io::Write;
        let mut file = fs::File::create(&huge).unwrap();
        let line = [b'x'; 1024];
        for _ in 0..(17 * 1024) {
            file.write_all(&line).unwrap();
        }
    }
    let playlists = library.playlists().len();
    match library.import_m3u8(&huge) {
        Err(LibraryError::Io(err)) => {
            assert_eq!(err.kind(), std::io::ErrorKind::FileTooLarge);
        }
        other => panic!("unexpected: {:?}", other.map(|i| i.matched)),
    }
    assert_eq!(
        library.playlists().len(),
        playlists,
        "no playlist is left behind"
    );
}

/// The path as a `file://` address, as other programs write one: everything but
/// letters, digits and a few signs as %XX. On Windows `C:\\Music\\a.mp3` is
/// `file:///C:/Music/a.mp3`.
fn file_url(path: &str) -> String {
    let path = if cfg!(windows) {
        format!("/{}", path.replace('\\', "/"))
    } else {
        path.to_string()
    };
    let mut url = String::from("file://");
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.:".contains(&byte) {
            url.push(byte as char);
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    url
}

/// An Apple Music library export: counts, dates and loved songs are merged into the
/// library's songs (matched by file, whatever the Unicode form of the path), the user's
/// playlists are made, and importing again changes nothing.
#[test]
fn an_apple_music_library_export_is_taken_over() {
    use unicode_normalization::UnicodeNormalization;
    let env = TestEnv::new();
    let (library, ids) = library_with_tracks(&env);
    let path_of = |id: TrackId| library.track(id).unwrap().path.clone();
    let url = |path: &std::path::Path, nfd: bool| {
        let text = path.to_string_lossy();
        let text: String = if nfd {
            text.nfd().collect()
        } else {
            text.nfc().collect()
        };
        file_url(&text)
    };
    library.record_play(ids[0]);
    let before = library.track(ids[0]).unwrap();
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>Tracks</key><dict>
<key>1</key><dict><key>Track ID</key><integer>1</integer><key>Play Count</key><integer>7</integer>
  <key>Play Date UTC</key><date>2020-01-01T00:00:00Z</date><key>Date Added</key><date>2001-01-01T00:00:00Z</date>
  <key>Location</key><string>{}</string></dict>
<key>2</key><dict><key>Track ID</key><integer>2</integer><key>Loved</key><true/>
  <key>Location</key><string>{}</string></dict>
<key>3</key><dict><key>Track ID</key><integer>3</integer><key>Play Count</key><integer>3</integer>
  <key>Location</key><string>file:///nowhere/gone.mp3</string></dict>
</dict><key>Playlists</key><array>
<dict><key>Name</key><string>Library</string><key>Master</key><true/><key>Playlist Items</key><array>
  <dict><key>Track ID</key><integer>1</integer></dict></array></dict>
<dict><key>Name</key><string>드라이브</string><key>Playlist Items</key><array>
  <dict><key>Track ID</key><integer>2</integer></dict><dict><key>Track ID</key><integer>3</integer></dict>
  <dict><key>Track ID</key><integer>1</integer></dict></array></dict>
</array></dict></plist>"#,
        url(&path_of(ids[0]), false),
        url(&path_of(ids[1]), true),
    );
    let file = env.dir.path().join("Library.xml");
    fs::write(&file, xml).unwrap();

    let result = library.import_apple_music(&file).expect("imports");
    assert_eq!(
        (result.matched, result.unmatched, result.playlists),
        (2, 1, 1)
    );
    let first = library.track(ids[0]).unwrap();
    assert_eq!(first.play_count, 7, "the higher count");
    assert_eq!(
        first.last_played_at, before.last_played_at,
        "the later play stays"
    );
    assert_eq!(first.added_at, 978_307_200, "the earlier date added");
    assert!(library.track(ids[1]).unwrap().favorite, "loved → favourite");
    let playlist = library
        .playlists()
        .into_iter()
        .find(|p| p.name == "드라이브")
        .expect("playlist made");
    assert_eq!(track_ids(&library, playlist.id), [ids[1], ids[0]]);
    assert_eq!(library.snapshot().get(ids[0]).unwrap().play_count, 7);
    // What the window shows (the snapshot) has the date too: sorting by date added
    // and `added:` searches go by it.
    let snapshot = library.snapshot();
    assert_eq!(snapshot.get(ids[0]).unwrap().added_at, 978_307_200);
    let recent: Vec<TrackId> = snapshot
        .search("added:30d")
        .into_iter()
        .map(|i| snapshot.tracks[i as usize].id)
        .collect();
    assert!(
        !recent.contains(&ids[0]),
        "added in 2001, not in the last 30 days"
    );
    assert!(recent.contains(&ids[1]));

    // Again: nothing more.
    let again = library.import_apple_music(&file).expect("imports");
    assert_eq!(again.playlists, 0);
    assert_eq!(library.track(ids[0]).unwrap().play_count, 7);
    assert_eq!(library.playlists().len(), 1);

    // Not an export.
    fs::write(&file, "<html></html>").unwrap();
    assert!(library.import_apple_music(&file).is_err());
}

/// An export made on another computer names files where they are there. A library
/// whose music was copied from that computer (a phone's) finds its songs by the folders
/// they are in and their names; asked to go by the place alone, it finds none.
#[test]
fn an_apple_music_export_from_another_computer_is_matched_by_folder_and_name() {
    let env = TestEnv::new();
    let (library, ids) = library_with_tracks(&env);
    // The same folders and file names, below a music folder that is not here.
    let elsewhere = |id: TrackId| {
        let path = library.track(id).unwrap().path.clone();
        let parts: Vec<String> = path
            .components()
            .rev()
            .take(2)
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        let mut url = String::from("file:///Users/someone/Music/Media/Artist/");
        for (index, part) in parts.iter().rev().enumerate() {
            if index > 0 {
                url.push('/');
            }
            for byte in part.bytes() {
                if byte.is_ascii_alphanumeric() || b"-_.".contains(&byte) {
                    url.push(byte as char);
                } else {
                    url.push_str(&format!("%{byte:02X}"));
                }
            }
        }
        url
    };
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>Tracks</key><dict>
<key>1</key><dict><key>Track ID</key><integer>1</integer><key>Play Count</key><integer>9</integer>
  <key>Location</key><string>{}</string></dict>
<key>2</key><dict><key>Track ID</key><integer>2</integer><key>Loved</key><true/>
  <key>Location</key><string>{}</string></dict>
<key>3</key><dict><key>Track ID</key><integer>3</integer><key>Play Count</key><integer>3</integer>
  <key>Location</key><string>file:///Users/someone/Music/Media/Artist/Nowhere/gone.mp3</string></dict>
</dict><key>Playlists</key><array>
<dict><key>Name</key><string>Mac에서</string><key>Playlist Items</key><array>
  <dict><key>Track ID</key><integer>2</integer></dict><dict><key>Track ID</key><integer>1</integer></dict>
  <dict><key>Track ID</key><integer>3</integer></dict></array></dict>
</array></dict></plist>"#,
        elsewhere(ids[0]),
        elsewhere(ids[1]),
    );
    let file = env.dir.path().join("Library.xml");
    fs::write(&file, xml).unwrap();

    // By the place alone (as on the computer the export was made on): nothing is here.
    let by_place = library.import_apple_music(&file).expect("imports");
    assert_eq!(
        (by_place.matched, by_place.unmatched, by_place.playlists),
        (0, 3, 0)
    );
    assert_eq!(library.track(ids[0]).unwrap().play_count, 0);

    let result = library
        .import_apple_music_from(&file, true)
        .expect("imports");
    assert_eq!(
        (result.matched, result.unmatched, result.playlists),
        (2, 1, 1)
    );
    assert_eq!(library.track(ids[0]).unwrap().play_count, 9);
    assert!(library.track(ids[1]).unwrap().favorite);
    let playlist = library
        .playlists()
        .into_iter()
        .find(|p| p.name == "Mac에서")
        .expect("playlist made");
    assert_eq!(track_ids(&library, playlist.id), [ids[1], ids[0]]);
}

/// The app's own library data, written on one device and taken in on others whose
/// music is the same folders and files below a music folder that lies elsewhere.
#[test]
fn library_data_written_here_is_taken_in_on_another_device() {
    use oneum::library::backup::{Search, is_of_a_later_version};
    let env = TestEnv::new();
    let (library, ids) = library_with_tracks(&env);
    library.record_play(ids[0]);
    library.record_play(ids[2]);
    library.set_favorite(&[ids[1]], true).unwrap();
    let list = library.create_playlist("드라이브").unwrap();
    library.add_to_playlist(list, &[ids[1], ids[0]]).unwrap();
    let searches = [Search {
        name: "Loved".into(),
        query: "fav:yes".into(),
    }];
    let file = env.dir.path().join("OnEum Library.json");
    let written = library.export_data(&file, &searches).expect("writes");
    assert_eq!((written.songs, written.playlists), (5, 1));
    // The file names songs from their music folder on, and tells nothing of where that
    // folder lies on this device.
    let text = fs::read_to_string(&file).unwrap();
    assert!(text.contains("music/앨범/곡 1.wav"), "{text}");
    assert!(!text.contains(&*env.dir.path().to_string_lossy()));

    // Another device with the same music. It has heard a song itself, just now; what
    // the file tells of happened long before.
    let mut data: serde_json::Value = serde_json::from_str(&text).unwrap();
    for play in data["plays"].as_array_mut().unwrap() {
        play[1] = serde_json::json!(1_000_000_000 + play[0].as_i64().unwrap());
    }
    data["songs"][0]["added"] = serde_json::json!(978_307_200);
    fs::write(&file, data.to_string()).unwrap();
    let there = TestEnv::new();
    let (other, theirs) = library_with_tracks(&there);
    other.record_play(theirs[4]);
    let result = other.import_data(&file).expect("takes in");
    assert_eq!(
        (result.matched, result.unmatched, result.playlists),
        (5, 0, 1)
    );
    assert_eq!(result.searches, searches);
    let first = other.track(theirs[0]).unwrap();
    assert_eq!(first.play_count, 1);
    assert_eq!(
        first.last_played_at,
        library.track(ids[0]).unwrap().last_played_at
    );
    assert_eq!(first.added_at, 978_307_200, "the earlier date added");
    assert!(other.track(theirs[1]).unwrap().favorite);
    assert!(!other.track(theirs[0]).unwrap().favorite);
    let playlist = other
        .playlists()
        .into_iter()
        .find(|p| p.name == "드라이브")
        .expect("playlist made");
    assert_eq!(track_ids(&other, playlist.id), [theirs[1], theirs[0]]);
    // The plays themselves came too, each in its place in time: what this device heard
    // just now is still what was heard last.
    assert_eq!(other.plays_since(0).len(), 3);
    assert_eq!(other.recent_plays(10), [theirs[4], theirs[2], theirs[0]]);
    assert_eq!(other.snapshot().get(theirs[0]).unwrap().play_count, 1);

    // Again: nothing more.
    let again = other.import_data(&file).expect("takes in");
    assert_eq!((again.matched, again.playlists), (5, 0));
    assert_eq!(other.plays_since(0).len(), 3);
    assert_eq!(other.playlists().len(), 1);
    assert_eq!(other.recent_plays(10), [theirs[4], theirs[2], theirs[0]]);

    // A device whose music folder has another name, with one song missing and a
    // playlist of the same name that holds other songs.
    let third = TestEnv::new();
    for i in 1..=4u32 {
        write_tagged_wav(
            &third.dir.path().join(format!("노래/앨범/곡 {i}.wav")),
            200 + i * 100,
            &format!("T{i}"),
            "아이유",
            "앨범",
        );
    }
    let last = third.open();
    last.add_folder(&third.dir.path().join("노래")).unwrap();
    wait_scan(&last);
    let by_title = |title: &str| {
        let snapshot = last.snapshot();
        snapshot
            .tracks
            .iter()
            .find(|t| t.title == title)
            .map(|t| t.id)
            .unwrap()
    };
    let own = last.create_playlist("드라이브").unwrap();
    last.add_to_playlist(own, &[by_title("T3")]).unwrap();
    let result = last.import_data(&file).expect("takes in");
    assert_eq!(
        (result.matched, result.unmatched, result.playlists),
        (4, 1, 1),
        "found by the folders they lie in and their names"
    );
    assert!(last.track(by_title("T2")).unwrap().favorite);
    let marked = last
        .playlists()
        .into_iter()
        .find(|p| p.name == "드라이브 (2)")
        .expect("the name was taken: the list that came in is marked");
    assert_eq!(
        track_ids(&last, marked.id),
        [by_title("T2"), by_title("T1")]
    );
    assert_eq!(track_ids(&last, own), [by_title("T3")]);

    // What is not library data, and data of a later version of the app.
    fs::write(&file, "<html></html>").unwrap();
    let error = last.import_data(&file).unwrap_err();
    assert!(!is_of_a_later_version(&error));
    fs::write(&file, r#"{"format":"oneum-library-data","version":99}"#).unwrap();
    let error = last.import_data(&file).unwrap_err();
    assert!(is_of_a_later_version(&error));
    assert!(matches!(
        last.import_data(&env.dir.path().join("no such file")),
        Err(LibraryError::Io(_))
    ));
}

/// Discs of two artists lie in folders of one name with files of one name ("CD1/01").
/// Library data of a device that has the one artist, taken in on a device that has
/// only the other, gives that one nothing: the stars, the plays and the place in a
/// playlist are another song's, and there is no taking them back. The same music
/// below a music folder of another name, or deeper in one, is still found.
#[test]
fn library_data_does_not_take_a_song_for_one_of_another_artist() {
    let env = TestEnv::new();
    let music = env.dir.path().join("Music");
    write_tagged_wav(
        &music.join("Bach/CD1/01.wav"),
        300,
        "Bach One",
        "Bach",
        "Works",
    );
    write_tagged_wav(
        &music.join("Bach/CD1/02.wav"),
        400,
        "Bach Two",
        "Bach",
        "Works",
    );
    write_tagged_wav(&music.join("Both/Disc/01.wav"), 500, "Both", "X", "Disc");
    let library = env.open();
    library.add_folder(&music).unwrap();
    wait_scan(&library);
    let id_in = |library: &Library, title: &str| {
        let snapshot = library.snapshot();
        let track = snapshot.tracks.iter().find(|t| t.title == title);
        track.map(|t| t.id).unwrap()
    };
    let (bach, both) = (id_in(&library, "Bach One"), id_in(&library, "Both"));
    library.set_rating(&[bach], 5).unwrap();
    library.set_favorite(&[bach], true).unwrap();
    library.record_play(bach);
    let list = library.create_playlist("Baroque").unwrap();
    library.add_to_playlist(list, &[bach, both]).unwrap();
    let file = env.dir.path().join("OnEum Library.json");
    library.export_data(&file, &[]).expect("writes");

    // A device with the other artist's disc, under a music folder of another name.
    let there = TestEnv::new();
    let music = there.dir.path().join("노래");
    write_tagged_wav(
        &music.join("Mozart/CD1/01.wav"),
        300,
        "Mozart One",
        "Mozart",
        "Works",
    );
    write_tagged_wav(&music.join("Both/Disc/01.wav"), 500, "Both", "X", "Disc");
    let other = there.open();
    other.add_folder(&music).unwrap();
    wait_scan(&other);
    let result = other.import_data(&file).expect("takes in");
    assert_eq!(
        (result.matched, result.unmatched, result.ambiguous),
        (1, 2, 0),
        "the song both have is found; Bach's are not here"
    );
    let mozart = other.track(id_in(&other, "Mozart One")).unwrap();
    assert_eq!(
        (mozart.rating, mozart.favorite, mozart.play_count),
        (0, false, 0),
        "what was done with Bach's song is not Mozart's"
    );
    assert!(other.plays_since(0).is_empty());
    let baroque = other
        .playlists()
        .into_iter()
        .find(|p| p.name == "Baroque")
        .expect("the playlist came");
    assert_eq!(track_ids(&other, baroque.id), [id_in(&other, "Both")]);

    // A device whose music folder lies above the one the data was written from.
    let deeper = TestEnv::new();
    let stuff = deeper.dir.path().join("Stuff");
    write_tagged_wav(
        &stuff.join("Music/Bach/CD1/01.wav"),
        300,
        "Bach One",
        "Bach",
        "Works",
    );
    write_tagged_wav(
        &stuff.join("Music/Bach/CD1/02.wav"),
        400,
        "Bach Two",
        "Bach",
        "Works",
    );
    let third = deeper.open();
    third.add_folder(&stuff).unwrap();
    wait_scan(&third);
    let result = third.import_data(&file).expect("takes in");
    assert_eq!(
        (result.matched, result.unmatched, result.ambiguous),
        (2, 1, 0)
    );
    let found = third.track(id_in(&third, "Bach One")).unwrap();
    assert_eq!(
        (found.rating, found.favorite, found.play_count),
        (5, true, 1)
    );
}

/// Two music folders of the same name give two songs one name in the library data.
/// Taken in where only one song of that name is, neither is taken for it: what one of
/// them was given (stars, a favourite) must not go to the other. They are counted
/// apart from songs that are not there. A playlist that was empty comes back empty;
/// one whose songs are not there is counted.
#[test]
fn library_data_does_not_take_one_song_for_another() {
    let env = TestEnv::new();
    let first = env.dir.path().join("a/Music");
    let second = env.dir.path().join("b/Music");
    write_tagged_wav(&first.join("Album/01.wav"), 300, "First", "X", "Album");
    write_tagged_wav(&first.join("Album/02.wav"), 500, "Other", "X", "Album");
    write_tagged_wav(&second.join("Album/01.wav"), 400, "Second", "X", "Album");
    let library = env.open();
    library.add_folder(&first).unwrap();
    library.add_folder(&second).unwrap();
    wait_scan(&library);
    let id_in = |library: &Library, title: &str| {
        library
            .snapshot()
            .tracks
            .iter()
            .find(|t| t.title == title)
            .map(|t| t.id)
            .unwrap()
    };
    let id = |title: &str| id_in(&library, title);
    library.set_rating(&[id("Second")], 5).unwrap();
    library.set_favorite(&[id("Second")], true).unwrap();
    library.set_rating(&[id("Other")], 3).unwrap();
    library.create_playlist("나중에").unwrap();
    let only_second = library.create_playlist("B만").unwrap();
    library
        .add_to_playlist(only_second, &[id("Second")])
        .unwrap();
    let file = env.dir.path().join("OnEum Library.json");
    let written = library.export_data(&file, &[]).expect("writes");
    assert_eq!((written.songs, written.playlists), (3, 2));

    let there = TestEnv::new();
    let music = there.dir.path().join("Music");
    write_tagged_wav(&music.join("Album/01.wav"), 300, "First", "X", "Album");
    write_tagged_wav(&music.join("Album/02.wav"), 500, "Other", "X", "Album");
    let other = there.open();
    other.add_folder(&music).unwrap();
    wait_scan(&other);
    let result = other.import_data(&file).expect("takes in");
    assert_eq!(
        (result.matched, result.unmatched, result.ambiguous),
        (1, 0, 2),
        "the two songs of one name are in doubt, not missing and not matched"
    );
    let one = other.track(id_in(&other, "First")).unwrap();
    assert_eq!(one.rating, 0, "the other song's stars stay with it");
    assert!(!one.favorite, "and so does its favourite");
    assert_eq!(other.track(id_in(&other, "Other")).unwrap().rating, 3);
    assert_eq!(
        (result.playlists, result.playlists_without_songs),
        (1, 1),
        "the empty list is made; the one whose song is in doubt is counted"
    );
    let later = other
        .playlists()
        .into_iter()
        .find(|p| p.name == "나중에")
        .expect("the empty playlist came back");
    assert!(track_ids(&other, later.id).is_empty());

    // Again: nothing more.
    let again = other.import_data(&file).expect("takes in");
    assert_eq!(again.playlists, 0);
    assert_eq!(other.playlists().len(), 1);

    // Taken in where both songs are, each is found by its own folder's place... which
    // the file does not tell: the two stay in doubt here as well.
    let both = library.import_data(&file).expect("takes in");
    assert_eq!((both.matched, both.ambiguous), (1, 2));
    assert_eq!(library.track(id("First")).unwrap().rating, 0);
}

/// A list with a song in it that cannot be told from another of its name (two files of
/// no music folder, `02.wav` both) is known for the one that is here all the same: with
/// that song in its place, or without it, as it came in before. It is not made again
/// without the song. A list that holds quite another song there is another list.
#[test]
fn library_data_does_not_make_a_list_again_for_a_song_in_doubt() {
    let device = || {
        let env = TestEnv::new();
        let song = |path: &str, ms: u32, title: &str| {
            let path = env.dir.path().join(path);
            write_tagged_wav(&path, ms, title, "X", "Album");
            path
        };
        song("Music/Album/known.wav", 300, "Known");
        song("Music/Album/other.wav", 350, "Other");
        let loose = [
            song("a/02.wav", 400, "First"),
            song("b/02.wav", 500, "Second"),
        ];
        let library = env.open();
        library.add_folder(&env.dir.path().join("Music")).unwrap();
        wait_scan(&library);
        assert_eq!(library.import_files(&loose).len(), 2);
        let ids = ["First", "Second", "Known", "Other"].map(|title| {
            let snapshot = library.snapshot();
            snapshot
                .tracks
                .iter()
                .find(|t| t.title == title)
                .unwrap()
                .id
        });
        (env, library, ids)
    };
    let lists = |library: &Library| -> Vec<(String, Vec<TrackId>)> {
        let mut lists: Vec<_> = library
            .playlists()
            .into_iter()
            .map(|list| (list.name.clone(), track_ids(library, list.id)))
            .collect();
        lists.sort();
        lists
    };
    let (env, library, [first, second, known, _]) = device();
    let mix = library.create_playlist("Mix").unwrap();
    library
        .add_to_playlist(mix, &[first, known, second, first])
        .unwrap();
    let file = env.dir.path().join("data.json");
    library.export_data(&file, &[]).expect("writes");

    // The library takes in its own data: every list is here.
    let before = lists(&library);
    let result = library.import_data(&file).expect("takes in");
    assert_eq!((result.matched, result.ambiguous), (2, 2));
    assert_eq!(lists(&library), before);
    assert_eq!(result.playlists, 0);

    // Another library: the list comes in without the songs in doubt, and once.
    let (_there, other, [_, second, known, _]) = device();
    assert_eq!(other.import_data(&file).expect("takes in").playlists, 1);
    assert_eq!(lists(&other), [("Mix".to_string(), vec![known])]);
    assert_eq!(other.import_data(&file).expect("takes in").playlists, 0);
    // The listener puts one of them back.
    let mix = other.playlists()[0].id;
    other.add_to_playlist(mix, &[second]).unwrap();
    assert_eq!(other.import_data(&file).expect("takes in").playlists, 0);
    assert_eq!(lists(&other), [("Mix".to_string(), vec![known, second])]);
    // Other lists of that name: one with a song of another name, one with a song too many.
    for places in [&[2, 3][..], &[2, 0, 1, 0]] {
        let (_there, other, ids) = device();
        let songs: Vec<TrackId> = places.iter().map(|&at| ids[at]).collect();
        let own = other.create_playlist("Mix").unwrap();
        other.add_to_playlist(own, &songs).unwrap();
        assert_eq!(other.import_data(&file).expect("takes in").playlists, 1);
        let expected = [
            ("Mix".to_string(), songs),
            ("Mix (2)".to_string(), vec![ids[2]]),
        ];
        assert_eq!(lists(&other), expected);
        assert_eq!(other.import_data(&file).expect("takes in").playlists, 0);
    }
}

/// A list the listener named with brackets of their own ("Drive (Live)") is not taken
/// for one the app marked where a name was taken ("Drive (2)"): a list of the same
/// songs that comes in by the bare name is made beside it, and only once.
#[test]
fn library_data_keeps_a_list_beside_one_named_with_brackets() {
    let env = TestEnv::new();
    let music = env.dir.path().join("Music");
    write_tagged_wav(&music.join("Album/01.wav"), 300, "First", "X", "Album");
    let library = env.open();
    library.add_folder(&music).unwrap();
    wait_scan(&library);
    library.create_playlist("Drive").unwrap();
    let file = env.dir.path().join("OnEum Library.json");
    let written = library.export_data(&file, &[]).expect("writes");
    assert_eq!(written.playlists, 1);

    let there = TestEnv::new();
    let music = there.dir.path().join("Music");
    write_tagged_wav(&music.join("Album/01.wav"), 300, "First", "X", "Album");
    let other = there.open();
    other.add_folder(&music).unwrap();
    wait_scan(&other);
    let live = other.create_playlist("Drive (Live)").unwrap();
    let result = other.import_data(&file).expect("takes in");
    assert_eq!(
        result.playlists, 1,
        "the empty list came in beside the listener's"
    );
    let names = |library: &Library| {
        let mut names: Vec<String> = library.playlists().into_iter().map(|p| p.name).collect();
        names.sort();
        names
    };
    assert_eq!(names(&other), ["Drive", "Drive (Live)"]);
    assert!(track_ids(&other, live).is_empty());
    // Again: nothing more.
    assert_eq!(other.import_data(&file).expect("takes in").playlists, 0);
    assert_eq!(names(&other), ["Drive", "Drive (Live)"]);

    // Where "Drive" holds other songs, the list comes in marked, and that one is
    // known for it from then on.
    let third = TestEnv::new();
    let music = third.dir.path().join("Music");
    write_tagged_wav(&music.join("Album/01.wav"), 300, "First", "X", "Album");
    let last = third.open();
    last.add_folder(&music).unwrap();
    wait_scan(&last);
    let own = last.create_playlist("Drive").unwrap();
    let song = last.snapshot().tracks[0].id;
    last.add_to_playlist(own, &[song]).unwrap();
    last.create_playlist("Drive (Live)").unwrap();
    assert_eq!(last.import_data(&file).expect("takes in").playlists, 1);
    assert_eq!(names(&last), ["Drive", "Drive (2)", "Drive (Live)"]);
    assert_eq!(last.import_data(&file).expect("takes in").playlists, 0);
    assert_eq!(last.playlists().len(), 3);
}

/// A file of an earlier build does not say which of its names begin with a music
/// folder's own name. One written where the music folder was the top of a drive
/// begins with the artist's folder ("Queen/Greatest Hits/01.wav"): that is no folder
/// name to leave out, and another artist's album of the same name is not taken for
/// it. The song itself is found, below a music folder and where the names are the
/// same but for the folder's.
#[test]
fn library_data_of_an_earlier_build_is_found_by_the_whole_of_its_names() {
    let written_by_an_earlier_build = |name: &str| {
        format!(
            r#"{{"format":"oneum-library-data","version":1,"written_at":1700000000,
            "songs":[{{"file":"{name}","plays":3,"favorite":true,"rating":5}}]}}"#
        )
    };
    let library_with = |song: &str| {
        let env = TestEnv::new();
        let music = env.dir.path().join("Music");
        write_tagged_wav(&music.join(song), 300, "One", "X", "Greatest Hits");
        let library = env.open();
        library.add_folder(&music).unwrap();
        wait_scan(&library);
        (env, library)
    };
    let taken = |library: &Library, name: &str, env: &TestEnv| {
        let file = env.dir.path().join("OnEum Library.json");
        fs::write(&file, written_by_an_earlier_build(name)).unwrap();
        let result = library.import_data(&file).expect("takes in");
        let song = library.snapshot().tracks[0].clone();
        (
            (result.matched, result.unmatched, result.ambiguous),
            (song.rating, song.favorite, song.play_count),
        )
    };

    // Another artist's album of that name: not the song.
    let (env, library) = library_with("ABBA/Greatest Hits/01.wav");
    assert_eq!(
        taken(&library, "Queen/Greatest Hits/01.wav", &env),
        ((0, 1, 0), (0, false, 0)),
        "what was given to Queen's song is not ABBA's"
    );
    // The song, below a music folder here.
    let (env, library) = library_with("Queen/Greatest Hits/01.wav");
    assert_eq!(
        taken(&library, "Queen/Greatest Hits/01.wav", &env),
        ((1, 0, 0), (5, true, 3))
    );
    // A name that does begin with its folder's name, as nearly all do: found where
    // the folder has another name, and where it lies inside the music folder.
    let (env, library) = library_with("Queen/Greatest Hits/01.wav");
    assert_eq!(
        taken(&library, "노래/Queen/Greatest Hits/01.wav", &env),
        ((1, 0, 0), (5, true, 3))
    );
    let (env, library) = library_with("노래/Queen/Greatest Hits/01.wav");
    assert_eq!(
        taken(&library, "노래/Queen/Greatest Hits/01.wav", &env),
        ((1, 0, 0), (5, true, 3))
    );
}

/// The listener's stars: kept in the database, found by search and by sorting, left
/// alone by a rescan, and carried to another device by the library data file.
#[test]
fn ratings_are_kept_found_and_carried() {
    use oneum::library::SortKey;
    let env = TestEnv::new();
    let (library, ids) = library_with_tracks(&env);
    library.set_rating(&[ids[0], ids[1]], 5).unwrap();
    library.set_rating(&[ids[1]], 3).unwrap();
    library.set_rating(&[ids[2]], 9).unwrap();
    assert_eq!(library.track(ids[0]).unwrap().rating, 5);
    assert_eq!(library.track(ids[1]).unwrap().rating, 3);
    assert_eq!(library.track(ids[2]).unwrap().rating, 5, "five at most");
    let snapshot = library.snapshot();
    let found = |query: &str| -> Vec<TrackId> {
        let mut found: Vec<TrackId> = snapshot
            .search(query)
            .into_iter()
            .map(|i| snapshot.tracks[i as usize].id)
            .collect();
        found.sort_unstable();
        found
    };
    let sorted = |mut ids: Vec<TrackId>| {
        ids.sort_unstable();
        ids
    };
    assert_eq!(found("rating:>=4"), sorted(vec![ids[0], ids[2]]));
    assert_eq!(found("별점:3"), [ids[1]]);
    assert_eq!(found("rating:0"), sorted(vec![ids[3], ids[4]]));
    let mut order: Vec<u32> = (0..snapshot.tracks.len() as u32).collect();
    snapshot.sort(&mut order, SortKey::Rating, false);
    let stars: Vec<u8> = order
        .iter()
        .map(|&i| snapshot.tracks[i as usize].rating)
        .collect();
    assert_eq!(stars, [5, 5, 3, 0, 0]);

    // A search may say the order of what it finds, and how many it wants: what a
    // smart playlist such as "my three best" is made of.
    let stars_of = |query: &str| -> Vec<u8> {
        snapshot
            .search(query)
            .into_iter()
            .map(|i| snapshot.tracks[i as usize].rating)
            .collect()
    };
    assert_eq!(stars_of("sort:rating limit:3"), [5, 5, 3]);
    assert_eq!(stars_of("rating:>=1 sort:-rating"), [3, 5, 5]);
    assert_eq!(stars_of("limit:2").len(), 2);
    assert!(
        stars_of("sort:colour").is_empty(),
        "an order that is none finds nothing"
    );

    // A rescan and a new start leave them as they are; none is a rating too.
    rescan(&library);
    library.set_rating(&[ids[2]], 0).unwrap();
    drop(snapshot);
    drop(library);
    let library = env.open();
    assert_eq!(library.track(ids[0]).unwrap().rating, 5);
    assert_eq!(library.track(ids[1]).unwrap().rating, 3);
    assert_eq!(library.track(ids[2]).unwrap().rating, 0);

    // On another device: a song that has stars there keeps them, the others take what
    // the file says.
    let file = env.dir.path().join("data.json");
    library.export_data(&file, &[]).expect("writes");
    let there = TestEnv::new();
    let (other, theirs) = library_with_tracks(&there);
    other.set_rating(&[theirs[1]], 1).unwrap();
    other.import_data(&file).expect("takes in");
    assert_eq!(other.track(theirs[0]).unwrap().rating, 5);
    assert_eq!(
        other.track(theirs[1]).unwrap().rating,
        1,
        "its own stars stay"
    );
    assert_eq!(other.track(theirs[2]).unwrap().rating, 0);
    assert_eq!(other.snapshot().get(theirs[0]).unwrap().rating, 5);
}

/// Taking in library data is all or nothing: when it fails in the middle (the second
/// playlist cannot be written; the plays cannot), nothing of the file is in, neither in
/// the database nor in what the app shows, and trying again right away ends with
/// exactly what the file holds: no list twice, none missing.
#[test]
fn library_data_that_fails_halfway_is_taken_in_whole_at_the_next_try() {
    let env = TestEnv::new();
    let (library, ids) = library_with_tracks(&env);
    library.record_play(ids[0]);
    library.set_rating(&[ids[1]], 4).unwrap();
    library.set_favorite(&[ids[2]], true).unwrap();
    let morning = library.create_playlist("Morning").unwrap();
    library.add_to_playlist(morning, &[ids[0], ids[1]]).unwrap();
    let night = library.create_playlist("Night").unwrap();
    library.add_to_playlist(night, &[ids[2]]).unwrap();
    let file = env.dir.path().join("data.json");
    let written = library.export_data(&file, &[]).expect("writes");
    assert_eq!(written.playlists, 2);

    let there = TestEnv::new();
    let (other, theirs) = library_with_tracks(&there);
    let db = rusqlite::Connection::open(there.paths().data_dir.join("library.db")).unwrap();
    let lists_in_the_database = || -> Vec<String> {
        db.prepare("SELECT name FROM playlists ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let count = |sql: &str| -> i64 { db.query_row(sql, [], |row| row.get(0)).unwrap() };
    let nothing_is_in = |when: &str| {
        assert_eq!(lists_in_the_database(), [""; 0], "{when}");
        assert!(other.playlists().is_empty(), "{when}");
        assert_eq!(
            count("SELECT COUNT(*) FROM tracks WHERE rating > 0 OR favorite OR play_count > 0"),
            0,
            "{when}"
        );
        assert_eq!(count("SELECT COUNT(*) FROM history"), 0, "{when}");
        let rated = other.track(theirs[1]).unwrap();
        assert_eq!((rated.rating, rated.favorite), (0, false), "{when}");
        assert!(!other.track(theirs[2]).unwrap().favorite, "{when}");
        assert_eq!(other.track(theirs[0]).unwrap().play_count, 0, "{when}");
        assert_eq!(other.snapshot().get(theirs[1]).unwrap().rating, 0, "{when}");
        assert!(other.plays_since(0).is_empty(), "{when}");
        assert!(other.recent_plays(10).is_empty(), "{when}");
    };

    // The second playlist cannot be written.
    db.execute_batch(
        "CREATE TRIGGER refuse_night BEFORE INSERT ON playlists WHEN NEW.name = 'Night'
         BEGIN SELECT RAISE(ABORT, 'simulated failure'); END;",
    )
    .unwrap();
    assert!(other.import_data(&file).is_err());
    nothing_is_in("the second playlist failed");
    db.execute_batch("DROP TRIGGER refuse_night").unwrap();

    // The plays, which are written last, cannot be.
    db.execute_batch(
        "CREATE TRIGGER refuse_plays BEFORE INSERT ON history
         BEGIN SELECT RAISE(ABORT, 'simulated failure'); END;",
    )
    .unwrap();
    assert!(other.import_data(&file).is_err());
    nothing_is_in("the plays failed");
    db.execute_batch("DROP TRIGGER refuse_plays").unwrap();

    // Again, at once: what the file holds, once.
    let whole = |other: &Library| {
        let mut lists: Vec<(String, Vec<TrackId>)> = other
            .playlists()
            .into_iter()
            .map(|list| (list.name, track_ids(other, list.id)))
            .collect();
        lists.sort();
        assert_eq!(
            lists,
            [
                ("Morning".to_string(), vec![theirs[0], theirs[1]]),
                ("Night".to_string(), vec![theirs[2]]),
            ]
        );
        assert_eq!(other.track(theirs[1]).unwrap().rating, 4);
        assert!(other.track(theirs[2]).unwrap().favorite);
        assert_eq!(other.track(theirs[0]).unwrap().play_count, 1);
        assert_eq!(other.plays_since(0).len(), 1);
        assert_eq!(other.recent_plays(10), [theirs[0]]);
    };
    let result = other.import_data(&file).expect("takes in");
    assert_eq!((result.matched, result.playlists), (5, 2));
    whole(&other);
    assert_eq!(lists_in_the_database(), ["Morning", "Night"]);
    let again = other.import_data(&file).expect("takes in");
    assert_eq!(again.playlists, 0);
    whole(&other);

    // And after a new start.
    drop(other);
    let other = there.open();
    whole(&other);
}

/// Lists of one name that come in beside a list of that name that is here are each
/// kept, marked and counted on: "Mix (2)", "Mix (3)", "Mix (4)" from library data,
/// "Mix (Apple Music)", "Mix (Apple Music 2)" from another player's export. Taken in
/// again, none of them is made a second time.
#[test]
fn lists_of_one_name_that_come_in_are_marked_and_counted_on() {
    let env = TestEnv::new();
    let (library, ids) = library_with_tracks(&env);
    for song in &ids[..3] {
        let list = library.create_playlist("Mix").unwrap();
        library.add_to_playlist(list, &[*song]).unwrap();
    }
    let file = env.dir.path().join("data.json");
    library.export_data(&file, &[]).expect("writes");

    let there = TestEnv::new();
    let (other, theirs) = library_with_tracks(&there);
    let own = other.create_playlist("Mix").unwrap();
    other.add_to_playlist(own, &[theirs[4]]).unwrap();
    let lists = |library: &Library| -> Vec<(String, Vec<TrackId>)> {
        let mut lists: Vec<_> = library
            .playlists()
            .into_iter()
            .map(|list| (list.name.clone(), track_ids(library, list.id)))
            .collect();
        lists.sort();
        lists
    };
    let named = |names: &[(&str, TrackId)]| -> Vec<(String, Vec<TrackId>)> {
        let mut lists: Vec<_> = names
            .iter()
            .map(|(name, song)| (name.to_string(), vec![*song]))
            .collect();
        lists.sort();
        lists
    };
    assert_eq!(other.import_data(&file).expect("takes in").playlists, 3);
    let after_data = [
        ("Mix", theirs[4]),
        ("Mix (2)", theirs[0]),
        ("Mix (3)", theirs[1]),
        ("Mix (4)", theirs[2]),
    ];
    assert_eq!(lists(&other), named(&after_data));
    assert_eq!(other.import_data(&file).expect("takes in").playlists, 0);
    assert_eq!(lists(&other), named(&after_data));

    // Another player's export with two lists of that name, of other songs again.
    let location = |id: TrackId| file_url(&other.track(id).unwrap().path.to_string_lossy());
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>Tracks</key><dict>
<key>1</key><dict><key>Track ID</key><integer>1</integer><key>Location</key><string>{}</string></dict>
<key>2</key><dict><key>Track ID</key><integer>2</integer><key>Location</key><string>{}</string></dict>
</dict><key>Playlists</key><array>
<dict><key>Name</key><string>Mix</string><key>Playlist Items</key><array>
  <dict><key>Track ID</key><integer>1</integer></dict></array></dict>
<dict><key>Name</key><string>Mix</string><key>Playlist Items</key><array>
  <dict><key>Track ID</key><integer>2</integer></dict></array></dict>
</array></dict></plist>"#,
        location(theirs[3]),
        location(theirs[4]),
    );
    let export = there.dir.path().join("Library.xml");
    fs::write(&export, xml).unwrap();
    assert_eq!(
        other
            .import_apple_music(&export)
            .expect("imports")
            .playlists,
        1
    );
    let mut after_export = after_data.to_vec();
    // (The second of them is the list that is here under the bare name already.)
    after_export.push(("Mix (Apple Music)", theirs[3]));
    assert_eq!(lists(&other), named(&after_export));
    assert_eq!(
        other
            .import_apple_music(&export)
            .expect("imports")
            .playlists,
        0
    );
    // A third list of that name, in a later export.
    let later = fs::read_to_string(&export)
        .unwrap()
        .replace(&location(theirs[4]), &location(theirs[1]));
    fs::write(&export, later).unwrap();
    assert_eq!(
        other
            .import_apple_music(&export)
            .expect("imports")
            .playlists,
        1
    );
    after_export.push(("Mix (Apple Music 2)", theirs[1]));
    assert_eq!(lists(&other), named(&after_export));
}

/// A damaged library data file says things no library holds: plays listened to for
/// longer than anyone lives, a song played four thousand million times. Taken in,
/// none of that is kept as it is: the statistics still add up (they went over the
/// edge of the numbers), and the song has the plays it had.
#[test]
fn library_data_that_says_what_no_library_holds_is_taken_in_without_it() {
    let env = TestEnv::new();
    let (library, ids) = library_with_tracks(&env);
    library.record_play(ids[0]);
    let file = env.dir.path().join("data.json");
    library.export_data(&file, &[]).expect("writes");
    let mut data: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    let song = data["plays"][0][0].clone();
    data["plays"] = serde_json::json!([
        [song, 1_500_000_000],
        [song, 1_500_000_100],
        [song, 1_500_000_200],
        [song, 1_500_000_300]
    ]);
    data["listened"] = serde_json::json!([u64::MAX, u64::MAX, u64::MAX, 61_000]);
    data["songs"][song.as_u64().unwrap() as usize]["plays"] = serde_json::json!(u32::MAX);
    fs::write(&file, data.to_string()).unwrap();

    let there = TestEnv::new();
    let (other, theirs) = library_with_tracks(&there);
    other.import_data(&file).expect("takes in");
    let plays = other.plays_since(0);
    assert_eq!(plays.len(), 4);
    let times: Vec<Option<u64>> = plays.iter().map(|play| play.2).collect();
    assert_eq!(times, [None, None, None, Some(61_000)]);
    let snapshot = other.snapshot();
    let stats = oneum::library::stats::listening(&snapshot, &plays);
    let length = snapshot.get(theirs[0]).unwrap().duration_ms;
    assert_eq!(stats.listened_ms, 3 * length + 61_000);
    assert_eq!(
        other.track(theirs[0]).unwrap().play_count,
        0,
        "a count no listener reaches is not the song's"
    );
}

/// Library data taken in while a song plays leaves the play that is going on where it
/// is: how long it is listened to is still written to it afterwards, not lost with a
/// history that was written anew around it.
#[test]
fn library_data_taken_in_while_a_song_plays_leaves_its_play_in_place() {
    let env = TestEnv::new();
    let (library, ids) = library_with_tracks(&env);
    // The data of another device: a play of long ago.
    library.record_play(ids[1]);
    let file = env.dir.path().join("data.json");
    library.export_data(&file, &[]).expect("writes");
    let mut data: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    data["plays"][0][1] = serde_json::json!(1_000_000_000);
    fs::write(&file, data.to_string()).unwrap();

    library.record_play(ids[0]);
    library.record_listened(ids[0], 1_000);
    library.import_data(&file).expect("takes in");
    library.record_listened(ids[0], 9_000);
    let plays = library.plays_since(0);
    assert_eq!(plays.len(), 3, "the play of long ago came in: {plays:?}");
    assert_eq!(plays[0], (ids[1], 1_000_000_000, None));
    let going_on = plays.iter().find(|play| play.0 == ids[0]).expect("counted");
    assert_eq!(going_on.2, Some(9_000), "written to the play that goes on");
    // And what was heard last is still told by the time, not by what came in last.
    assert_eq!(library.recent_plays(10), [ids[0], ids[1]]);
}

/// How long a play was listened to: noted for the play that was counted last, counted
/// by the statistics in place of the song's length, written with the library data and
/// taken in on another device, where a play that is there already gets it if it had
/// none.
#[test]
fn how_long_plays_were_listened_to_is_kept_counted_and_carried() {
    let env = TestEnv::new();
    let (library, ids) = library_with_tracks(&env);
    library.record_play(ids[0]);
    library.record_listened(ids[0], 1_000);
    library.record_listened(ids[0], 1_234);
    library.record_play(ids[1]);
    let plays = library.plays_since(0);
    let times: Vec<Option<u64>> = plays.iter().map(|play| play.2).collect();
    assert_eq!(times, [Some(1_234), None]);
    // In the statistics: what was listened to, and for the play of which that is not
    // known the length of its song.
    let snapshot = library.snapshot();
    let stats = oneum::library::stats::listening(&snapshot, &plays);
    let length = snapshot.get(ids[1]).unwrap().duration_ms;
    assert!(length > 0);
    assert_eq!((stats.plays, stats.listened_ms), (2, 1_234 + length));

    // A play that could not be written (here a trigger stands in for a busy or full
    // database) does not have its time put on the earlier play of its song.
    let db = rusqlite::Connection::open(env.paths().data_dir.join("library.db")).expect("db");
    db.execute_batch(
        "CREATE TRIGGER fail_history BEFORE INSERT ON history \
         BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
    )
    .expect("trigger");
    library.record_play(ids[0]);
    library.record_listened(ids[0], 99_000);
    db.execute_batch("DROP TRIGGER fail_history").expect("drop");
    assert_eq!(
        library.plays_since(0),
        plays,
        "the earlier play keeps its time"
    );

    // A new start keeps it.
    drop(snapshot);
    drop(library);
    let library = env.open();
    assert_eq!(library.plays_since(0), plays);

    // On another device, which has the first play already (taken in from an earlier
    // file, without its time) and one of its own.
    let file = env.dir.path().join("data.json");
    library.export_data(&file, &[]).expect("writes");
    let text = fs::read_to_string(&file).unwrap();
    assert!(text.contains(r#""listened":[1234,null]"#), "{text}");
    let mut earlier: serde_json::Value = serde_json::from_str(&text).unwrap();
    earlier.as_object_mut().unwrap().remove("listened");
    earlier["plays"].as_array_mut().unwrap().truncate(1);
    let earlier_file = env.dir.path().join("earlier.json");
    fs::write(&earlier_file, earlier.to_string()).unwrap();

    let there = TestEnv::new();
    let (other, theirs) = library_with_tracks(&there);
    other.import_data(&earlier_file).expect("takes in");
    assert_eq!(other.plays_since(0), [(theirs[0], plays[0].1, None)]);
    other.import_data(&file).expect("takes in");
    assert_eq!(
        other.plays_since(0),
        [
            (theirs[0], plays[0].1, Some(1_234)),
            (theirs[1], plays[1].1, None)
        ]
    );
}
