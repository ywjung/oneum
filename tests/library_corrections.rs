//! Correcting the album details of many songs in the library at once
//! (`library::correct`), and the songs that are in the library more than once
//! (`library::duplicates`). Nothing of either writes to a music file.

#[path = "library_support.rs"]
mod support;

use oneum::app::settings::{Pin, Settings};
use oneum::library::correct::{Change, FieldChange};
use oneum::library::duplicates::Kinship;
use oneum::library::{Library, LibraryError};
use oneum::model::{Correction, Track};
use std::fs;
use std::sync::Arc;
use support::*;

fn by_title(library: &Library, title: &str) -> Arc<Track> {
    library
        .snapshot()
        .tracks
        .iter()
        .find(|track| track.title == title)
        .cloned()
        .unwrap_or_else(|| panic!("no song called {title}"))
}

fn album_named(library: &Library, title: &str) -> String {
    by_title(library, title).album.clone()
}

fn set_album(album: &str) -> Change {
    Change {
        album: FieldChange::Set(album.into()),
        ..Change::default()
    }
}

fn measure(library: &Library) {
    assert!(library.measure_loudness(), "a run starts");
    assert!(library.wait_for_loudness(TIMEOUT), "the run ends in time");
}

/// What was measured of a song: its own gain, and its album's.
fn gains(library: &Library, title: &str) -> (Option<f32>, Option<f32>) {
    by_title(library, title)
        .measured
        .map_or((None, None), |m| (m.track_gain_db, m.album_gain_db))
}

/// What the files hold, byte for byte: nothing of the library's corrections may
/// change them.
fn files_of(dir: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut files: Vec<_> = walk(dir)
        .into_iter()
        .map(|path| {
            let bytes = fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect();
    files.sort();
    files
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(walk(&path));
        } else {
            found.push(path);
        }
    }
    found
}

/// Songs whose album is spelled two ways come together on one album once the
/// library is told so; the album artist and the disc number are corrected the same
/// way; the files stay as they were; and it can be taken back.
#[test]
fn album_details_are_corrected_in_the_library_and_not_in_the_files() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(
        &music.join("a/1.wav"),
        3_000,
        "One",
        "Band",
        "Greatest Hits",
    );
    write_tagged_wav(
        &music.join("b/2.wav"),
        3_000,
        "Two",
        "Band",
        "Greatest Hitz",
    );
    write_tagged_wav(
        &music.join("b/3.wav"),
        3_000,
        "Three",
        "Band",
        "Greatest Hitz",
    );
    let (library, _) = env.open_scanned();
    let files_before = files_of(&music);
    let snap = library.snapshot();
    assert_eq!(snap.albums().len(), 2, "two spellings, two albums");
    let one = by_title(&library, "One");
    let (two, three) = (by_title(&library, "Two"), by_title(&library, "Three"));

    let change = Change {
        album: FieldChange::Set("Greatest Hits".into()),
        album_artist: FieldChange::Set("The Band".into()),
        disc: FieldChange::Set(Some(1)),
        ..Change::default()
    };
    let done = library
        .correct(&[one.id, two.id, three.id], &change)
        .expect("corrected");
    assert_eq!(done.before.len(), 3);
    let snap = library.snapshot();
    assert_eq!(snap.albums().len(), 1, "one album now");
    for title in ["One", "Two", "Three"] {
        let track = by_title(&library, title);
        assert_eq!(track.album, "Greatest Hits");
        assert_eq!(track.album_artist, "The Band");
        assert_eq!(track.disc_no, Some(1));
        assert_eq!(Some(track.album_key), done.album_key);
    }
    // "One" had its album right: only the rest is corrected of it.
    assert_eq!(
        library.correction(one.id),
        Some(Correction {
            album_artist: Some("The Band".into()),
            disc: Some(Some(1)),
            ..Correction::default()
        })
    );
    let file = library.file_text(two.id).expect("corrected");
    assert_eq!((file.album.as_str(), file.disc_no), ("Greatest Hitz", None));
    // Searching finds the corrected names.
    assert_eq!(snap.search("album:\"greatest hits\"").len(), 3);
    assert_eq!(files_of(&music), files_before, "no file was written to");

    // The corrections outlive a new start of the app and a scan of the files.
    drop(snap);
    library.shutdown();
    drop(library);
    let library = env.open();
    rescan(&library);
    assert_eq!(library.snapshot().albums().len(), 1);
    assert_eq!(album_named(&library, "Two"), "Greatest Hits");

    // Taken back: each song has what it had before (nothing, here).
    library.restore_corrections(&done).expect("taken back");
    assert_eq!(library.snapshot().albums().len(), 2);
    assert_eq!(album_named(&library, "Two"), "Greatest Hitz");
    assert_eq!(library.correction(two.id), None);
    assert!(library.file_text(two.id).is_none());

    // Back to what the files say, field by field.
    library
        .correct(&[two.id], &change)
        .expect("corrected again");
    library
        .correct(
            &[two.id],
            &Change {
                album: FieldChange::FromFile,
                ..Change::default()
            },
        )
        .expect("the album from the file");
    let two_now = by_title(&library, "Two");
    assert_eq!(two_now.album, "Greatest Hitz");
    assert_eq!(two_now.album_artist, "The Band");
    assert_eq!(files_of(&music), files_before, "no file was written to");
}

/// A correction stays when the file's tag changes to something else, and is let go
/// once the file's tag says what the correction says.
#[test]
fn a_correction_lasts_until_the_file_says_the_same() {
    let env = TestEnv::new();
    let music = env.music();
    let path = music.join("a/1.wav");
    write_tagged_wav(&path, 3_000, "One", "Band", "Wrong");
    let (library, _) = env.open_scanned();
    let one = by_title(&library, "One");
    let set_right = Change {
        album: FieldChange::Set("Right".into()),
        ..Change::default()
    };
    library.correct(&[one.id], &set_right).expect("corrected");

    // Another tag in the file: the library keeps what it was told.
    write_tagged_wav(&path, 3_000, "One", "Band", "Still Wrong");
    rescan(&library);
    wait_until("the new tag is read", TIMEOUT, || {
        library
            .file_text(one.id)
            .is_some_and(|file| file.album == "Still Wrong")
    });
    assert_eq!(album_named(&library, "One"), "Right");

    // The file says it now: nothing is corrected any more, here or after a restart.
    write_tagged_wav(&path, 3_000, "One", "Band", "Right");
    rescan(&library);
    wait_until("the correction is let go", TIMEOUT, || {
        library.correction(one.id).is_none()
    });
    assert_eq!(album_named(&library, "One"), "Right");
    library.shutdown();
    drop(library);
    let library = env.open();
    assert_eq!(library.correction(one.id), None);
    write_tagged_wav(&path, 3_000, "One", "Band", "Wrong Again");
    rescan(&library);
    wait_until("the file's tag is followed again", TIMEOUT, || {
        album_named(&library, "One") == "Wrong Again"
    });
}

/// Copies of one file, the same recording in another format and another edition are
/// grouped; a copy taken out of the library hands its record to the one that stays,
/// is passed by at the next scan, and comes back when that is taken back.
#[test]
fn songs_in_the_library_more_than_once_are_grouped_and_a_copy_folded() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a/song.wav"), 12_000, "Song", "Band", "Album");
    fs::create_dir_all(music.join("b")).unwrap();
    fs::copy(music.join("a/song.wav"), music.join("b/song.wav")).unwrap();
    write_wav_of(
        &music.join("c/live.wav"),
        20_000,
        30,
        &[("INAM", "Song (Live)"), ("IART", "Band"), ("IPRD", "Live")],
    );
    write_tagged_wav(&music.join("d/other.wav"), 5_000, "Other", "Band", "Album");
    let (library, _) = env.open_scanned();
    library.fill_sound_prints();
    let files_before = files_of(&music);

    let groups = library.duplicate_groups(None).groups;
    assert_eq!(groups.len(), 1, "{groups:?}");
    let kin: Vec<Kinship> = groups[0].songs.iter().map(|(_, k)| *k).collect();
    assert_eq!(kin, [Kinship::First, Kinship::Copy, Kinship::OtherEdition]);
    let first = Arc::clone(&groups[0].songs[0].0);
    let copy = Arc::clone(&groups[0].songs[1].0);
    library.set_favorite(&[copy.id], true).unwrap();
    library.set_rating(&[copy.id], 4).unwrap();
    let list = library.create_playlist("Mix").unwrap();
    library.add_to_playlist(list, &[copy.id]).unwrap();

    let folded = library.fold_copy(copy.id, first.id).expect("taken out");
    assert!(folded.is_copy());
    assert!(library.track(copy.id).is_none(), "out of the library");
    let kept = library.track(first.id).expect("stays");
    assert!(kept.favorite && kept.rating == 4, "{kept:?}");
    assert_eq!(
        library
            .playlist_items(list)
            .iter()
            .map(|item| item.track_id)
            .collect::<Vec<_>>(),
        [first.id]
    );
    rescan(&library);
    assert!(
        library
            .snapshot()
            .tracks
            .iter()
            .all(|t| t.path != copy.path),
        "the copy's file is passed by"
    );
    assert_eq!(library.duplicate_groups(None).groups[0].songs.len(), 2);

    library.unlink(&folded).expect("taken back");
    let back = library.track(copy.id).expect("back");
    assert!(back.favorite && back.rating == 4);
    let kept = library.track(first.id).expect("stays");
    assert!(!kept.favorite && kept.rating == 0, "{kept:?}");
    rescan(&library);
    assert!(library.track(copy.id).is_some(), "it stays after a scan");
    assert_eq!(library.duplicate_groups(None).groups[0].songs.len(), 3);
    assert_eq!(files_of(&music), files_before, "no file was touched");
}

/// A song that takes over another (a moved file the scan follows) takes over what was
/// corrected of it.
#[test]
fn a_moved_song_keeps_what_was_corrected_of_it() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a/1.wav"), 12_000, "One", "Band", "Wrong");
    let (library, _) = env.open_scanned();
    let one = by_title(&library, "One");
    library
        .correct(
            &[one.id],
            &Change {
                album: FieldChange::Set("Right".into()),
                ..Change::default()
            },
        )
        .expect("corrected");
    fs::create_dir_all(music.join("b")).unwrap();
    fs::rename(music.join("a/1.wav"), music.join("b/1.wav")).unwrap();
    rescan(&library);
    wait_until("the move is followed", TIMEOUT, || {
        library
            .snapshot()
            .tracks
            .iter()
            .any(|t| t.title == "One" && t.path.ends_with("b/1.wav"))
    });
    let moved = by_title(&library, "One");
    assert_eq!(moved.album, "Right");
    assert_eq!(library.snapshot().tracks.len(), 1);
}

/// A copy is taken out only for a song that can be played: where the file of the one
/// that is to stay went since the window listed it, or the library knows that it is
/// gone, the copy stays in the library with all that was done with it.
#[test]
fn a_copy_is_not_taken_out_for_a_song_whose_file_is_gone() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a/song.wav"), 12_000, "Song", "Band", "Album");
    write_wav_of(
        &music.join("b/live.wav"),
        20_000,
        30,
        &[("INAM", "Song (Live)"), ("IART", "Band"), ("IPRD", "Live")],
    );
    let (library, _) = env.open_scanned();
    let (song, live) = (
        by_title(&library, "Song"),
        by_title(&library, "Song (Live)"),
    );
    library.set_favorite(&[live.id], true).unwrap();
    library.record_play(song.id);

    fs::remove_file(&live.path).unwrap();
    let refused = library.fold_copy(song.id, live.id);
    assert!(
        matches!(refused, Err(LibraryError::NotFound)),
        "{refused:?}"
    );
    let kept = library.track(song.id).expect("still in the library");
    assert_eq!(kept.play_count, 1);
    assert_eq!(library.removed_count(), 0, "its file is not passed by");

    // The library looked again and knows it for a missing song now (kept for its
    // heart): that takes no song over either.
    wait_until("the song is known to be missing", TIMEOUT, || {
        library.track(live.id).is_some_and(|track| !track.available)
    });
    let refused = library.fold_copy(song.id, live.id);
    assert!(
        matches!(refused, Err(LibraryError::NotFound)),
        "{refused:?}"
    );
    assert!(library.track(song.id).is_some());
    assert_eq!(library.removed_count(), 0);
}

/// A collection is copied to a new place, the new folder added and the old one taken
/// away: what was corrected of a song goes to its copy, also where nothing else was
/// done with the song.
#[test]
fn corrections_go_to_the_copy_when_a_folder_is_removed() {
    let env = TestEnv::new();
    let music = env.music();
    let drive = env.dir.path().join("drive");
    write_tagged_wav(&music.join("a/1.wav"), 12_000, "One", "Band", "Wrong");
    write_tagged_wav(&music.join("a/2.wav"), 13_000, "Twoo", "Band", "Wrong");
    let (library, root) = env.open_scanned();
    let (one, two) = (by_title(&library, "One"), by_title(&library, "Twoo"));
    library
        .correct(&[one.id], &set_album("Right"))
        .expect("corrected");
    let retitled = Change {
        title: FieldChange::Set("Two".into()),
        year: FieldChange::Set(Some(1999)),
        ..Change::default()
    };
    library.correct(&[two.id], &retitled).expect("corrected");

    fs::create_dir_all(drive.join("a")).unwrap();
    for name in ["a/1.wav", "a/2.wav"] {
        fs::copy(music.join(name), drive.join(name)).unwrap();
    }
    library.add_folder(&drive).expect("added");
    wait_scan(&library);
    library.remove_folder(root).expect("removed");
    assert_eq!(library.snapshot().tracks.len(), 2, "the copies are left");
    assert_eq!(album_named(&library, "One"), "Right");
    assert_eq!(by_title(&library, "Two").year, Some(1999));
}

/// What was corrected of a copy that is taken out goes to the song that stays only
/// where the two files say the same of what was corrected: a file that names another
/// album stays on that one.
#[test]
fn a_copy_hands_its_corrections_over_only_where_the_files_agree() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a/mp3.wav"), 12_000, "Song", "Band", "Ablum");
    write_tagged_wav(
        &music.join("b/flac.wav"),
        12_100,
        "Song",
        "Band",
        "Album (Deluxe)",
    );
    write_tagged_wav(&music.join("c/aac.wav"), 12_200, "Song", "Band", "Ablum");
    let (library, _) = env.open_scanned();
    let at = |name: &str| {
        library
            .snapshot()
            .tracks
            .iter()
            .find(|track| track.path.ends_with(name))
            .cloned()
            .expect("there")
    };
    let (copy, other, same) = (at("a/mp3.wav"), at("b/flac.wav"), at("c/aac.wav"));
    library
        .correct(&[copy.id], &set_album("Best Of"))
        .expect("corrected");

    // Of another album by its own file: it stays there.
    let folded = library.fold_copy(copy.id, other.id).expect("taken out");
    let kept = library.track(other.id).expect("stays");
    assert_eq!(kept.album, "Album (Deluxe)");
    assert_eq!(library.correction(other.id), None);
    // Taken back, the copy has its correction again.
    library.unlink(&folded).expect("taken back");
    assert_eq!(library.track(copy.id).expect("back").album, "Best Of");
    assert_eq!(library.correction(other.id), None);

    // Of the same album by its own file, wrong in the same way: corrected with it.
    let folded = library.fold_copy(copy.id, same.id).expect("taken out");
    assert_eq!(library.track(same.id).expect("stays").album, "Best Of");
    library.unlink(&folded).expect("taken back");
    assert_eq!(library.track(copy.id).expect("back").album, "Best Of");
    assert_eq!(library.track(same.id).expect("stays").album, "Ablum");
}

/// Albums whose songs become others by a correction have no album gain any more until
/// they are measured again; what was measured of each song stays, and so do the other
/// albums. Taking the correction back does the same.
#[test]
fn albums_that_a_correction_changes_are_measured_again() {
    let env = TestEnv::new();
    let music = env.music();
    for (file, period, title, album) in [
        ("a/1.wav", 40, "One", "Greatest Hits"),
        ("b/2.wav", 8, "Two", "Greatest Hitz"),
        ("b/3.wav", 20, "Three", "Greatest Hitz"),
        ("c/4.wav", 40, "Four", "Another"),
    ] {
        let info = [("INAM", title), ("IART", "Band"), ("IPRD", album)];
        write_wav_of(&music.join(file), 3_000, period, &info);
    }
    let (library, _) = env.open_scanned();
    measure(&library);
    let titles = ["One", "Two", "Three", "Four"];
    let before = titles.map(|title| gains(&library, title));
    assert!(
        before
            .iter()
            .all(|(song, album)| song.is_some() && album.is_some())
    );
    assert_ne!(before[0].1, before[1].1, "two albums, two gains");
    assert_eq!(before[1].1, before[2].1);

    // "Two" joins the album of "One": both albums are others than were measured.
    let (one, two) = (by_title(&library, "One"), by_title(&library, "Two"));
    let join = Change {
        album: FieldChange::Set("Greatest Hits".into()),
        album_artist: FieldChange::Set("Band".into()),
        ..Change::default()
    };
    let done = library
        .correct(&[one.id, two.id], &join)
        .expect("corrected");
    let not_measured = |library: &Library| {
        for (title, (song, album)) in titles.into_iter().zip(before) {
            let of_album = if title == "Four" { album } else { None };
            assert_eq!(gains(library, title), (song, of_album), "{title}");
        }
    };
    not_measured(&library);
    // (Nor after the app is started again.)
    library.shutdown();
    drop(library);
    let library = env.open();
    not_measured(&library);

    measure(&library);
    assert_eq!(
        library.loudness_status().total,
        3,
        "the two albums, no more"
    );
    let joined = gains(&library, "One").1;
    assert!(joined.is_some());
    assert_eq!(gains(&library, "Two").1, joined, "one album, one gain");
    assert_eq!(
        gains(&library, "Three").1,
        before[2].0,
        "alone on its album"
    );
    measure(&library);
    assert_eq!(library.loudness_status().total, 0, "nothing is left to do");

    library.restore_corrections(&done).expect("taken back");
    not_measured(&library);
    measure(&library);
    assert_eq!(titles.map(|title| gains(&library, title)), before);
}

/// A song is copied to another place, the copy is put on another album by a correction,
/// and the first file goes: the song is found again in the copy and takes its
/// correction over. The gain of the album it left is not its own any more, nor is it
/// that album's.
#[test]
fn a_moved_song_that_comes_to_another_album_has_no_gain_of_the_one_it_left() {
    let env = TestEnv::new();
    let music = env.music();
    for (file, period, title) in [("a/1.wav", 40, "One"), ("a/2.wav", 8, "Two")] {
        let info = [("INAM", title), ("IART", "Band"), ("IPRD", "First")];
        write_wav_of(&music.join(file), 3_000, period, &info);
    }
    let (library, _) = env.open_scanned();
    measure(&library);
    let one = by_title(&library, "One");
    let [(of_one, album), (of_two, _)] = ["One", "Two"].map(|title| gains(&library, title));
    assert!(of_one.is_some() && album.is_some());

    let (first, copy) = (music.join("a/1.wav"), music.join("b/1.wav"));
    let written = fs::metadata(&first).unwrap().modified().unwrap();
    fs::create_dir_all(copy.parent().unwrap()).unwrap();
    fs::copy(&first, &copy).unwrap();
    let opened = fs::File::options().write(true).open(&copy).unwrap();
    opened.set_modified(written).unwrap();
    drop(opened);
    rescan(&library);
    let snapshot = library.snapshot();
    let copied = snapshot.tracks.iter().find(|t| t.path == copy).unwrap();
    let another = Change {
        album: FieldChange::Set("Second".into()),
        ..Change::default()
    };
    library.correct(&[copied.id], &another).expect("corrected");
    fs::remove_file(&first).unwrap();
    rescan(&library);

    let moved = library.track(one.id).expect("the same song");
    assert_eq!((&moved.path, moved.album.as_str()), (&copy, "Second"));
    assert_eq!(gains(&library, "One"), (of_one, None));
    assert_eq!(gains(&library, "Two"), (of_two, None));
}

/// A copy that is taken out and put back has what was measured and checked of it.
#[test]
fn what_was_measured_of_a_copy_comes_back_with_it() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a/song.wav"), 3_000, "Song", "Band", "Album");
    write_tagged_wav(&music.join("b/song.wav"), 3_100, "Song", "Band", "Other");
    let (library, _) = env.open_scanned();
    measure(&library);
    assert!(library.check_files() && library.wait_for_checks(TIMEOUT));
    let snapshot = library.snapshot();
    let on = |album: &str| {
        let found = snapshot.tracks.iter().find(|track| track.album == album);
        Arc::clone(found.expect("there"))
    };
    let (copy, first) = (on("Album"), on("Other"));
    assert!(copy.measured.is_some() && copy.check.is_some());
    let folded = library.fold_copy(copy.id, first.id).expect("taken out");
    library.unlink(&folded).expect("taken back");
    let back = library.track(copy.id).expect("back");
    assert_eq!((back.measured, back.check), (copy.measured, copy.check));
    library.shutdown();
    drop(library);
    let library = env.open();
    let back = library.track(copy.id).expect("there");
    assert_eq!((back.measured, back.check), (copy.measured, copy.check));
}

/// An album the listener corrected the title of, whose songs name no album artist, is
/// told apart by its folder. When that folder gets another path (an iPhone app that is
/// updated), what was kept under the album's key is told which key it has now.
/// (As the other tests of a library that moves with its folder, in `library_scan.rs`:
/// only an iPhone's does, and its paths are told apart by "/".)
#[cfg(unix)]
#[test]
fn a_corrected_album_is_followed_when_the_container_moves() {
    let dir = tempfile::tempdir().unwrap();
    let paths = |home: &std::path::Path| oneum::library::LibraryPaths {
        data_dir: home.join("Library/data"),
        cache_dir: home.join("Library/cache"),
    };
    let before = dir.path().join("Application/A");
    let music = before.join("Documents");
    write_tagged_wav(&music.join("Album/one.wav"), 1_000, "One", "Band", "Ablum");
    let key_before = {
        let (library, _) = Library::open_in_home(paths(&before), &before).unwrap();
        library.add_folder(&music).unwrap();
        wait_scan(&library);
        let one = by_title(&library, "One");
        library
            .correct(&[one.id], &set_album("Album"))
            .expect("corrected");
        library.shutdown();
        by_title(&library, "One").album_key
    };
    let after = dir.path().join("Application/B");
    fs::rename(&before, &after).unwrap();
    let (library, report) = Library::open_in_home(paths(&after), &after).unwrap();
    let one = by_title(&library, "One");
    assert_eq!(one.album, "Album");
    assert_ne!(one.album_key, key_before, "the folder's path is in the key");
    let changed = &report.album_keys_changed;
    assert!(
        changed.contains(&(key_before, one.album_key)),
        "{changed:?}"
    );
}

/// An album that a correction makes another one takes what is kept under its key (a pin)
/// along, and so does the undo; an album that still has songs keeps it.
#[test]
fn a_corrected_album_takes_its_pin_along() {
    let env = TestEnv::new();
    let music = env.music();
    for (file, title, album) in [
        ("a/1.wav", "One", "Ablum"),
        ("a/2.wav", "Two", "Ablum"),
        ("a/3.wav", "Three", "Ablum"),
        ("b/4.wav", "Four", "Album"),
    ] {
        write_tagged_wav(&music.join(file), 3_000, title, "Band", album);
    }
    let (library, _) = env.open_scanned();
    let id = |title: &str| by_title(&library, title).id;
    let key = |title: &str| by_title(&library, title).album_key;
    let pinned = |key: u64| Settings {
        pinned: vec![Pin::Album(key)],
        ..Settings::default()
    };
    let old = key("One");

    // One song of three goes: the album is there as before.
    let done = library.correct(&[id("One")], &set_album("Else")).unwrap();
    assert_eq!(done.album_keys_changed, []);
    let changed = library.restore_corrections(&done).expect("taken back");
    assert_eq!(key("One"), old);
    // (The album the song had to itself is gone again.)
    assert_eq!(changed, [(done.album_key.unwrap(), old)]);

    // All of them go, two to one album and one to another: the pin goes with the two.
    let done = library.correct(&[id("One")], &set_album("Else")).unwrap();
    let rest = library
        .correct(&[id("Two"), id("Three")], &set_album("Album"))
        .unwrap();
    assert_eq!(rest.album_keys_changed, [(old, key("Two"))]);
    let mut settings = pinned(old);
    assert!(settings.follow_album_keys(&rest.album_keys_changed));
    assert_eq!(settings.pinned, [Pin::Album(key("Three"))]);
    let changed = library.restore_corrections(&rest).expect("taken back");
    assert_eq!(key("Two"), old);
    library.restore_corrections(&done).expect("taken back");

    // (Both albums lie in folders of their own and name no album artist: each has a key
    // of its own, and the one that "Two" and "Three" made is gone.)
    let mut settings = pinned(rest.album_key.unwrap());
    assert!(settings.follow_album_keys(&changed));
    assert_eq!(settings.pinned, [Pin::Album(old)]);
}
