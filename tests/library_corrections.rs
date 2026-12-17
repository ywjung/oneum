//! Correcting the album details of many songs in the library at once
//! (`library::correct`), and the songs that are in the library more than once
//! (`library::duplicates`). Nothing of either writes to a music file.

#[path = "library_support.rs"]
mod support;

use oneum::library::Library;
use oneum::library::correct::{AlbumChange, FieldChange};
use oneum::library::duplicates::Kinship;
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

    let change = AlbumChange {
        album: FieldChange::Set("Greatest Hits".into()),
        album_artist: FieldChange::Set("The Band".into()),
        disc: FieldChange::Set(Some(1)),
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
            album: None,
            album_artist: Some("The Band".into()),
            disc: Some(Some(1)),
        })
    );
    let file = library.file_album(two.id).expect("corrected");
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
    assert!(library.file_album(two.id).is_none());

    // Back to what the files say, field by field.
    library
        .correct(&[two.id], &change)
        .expect("corrected again");
    library
        .correct(
            &[two.id],
            &AlbumChange {
                album: FieldChange::FromFile,
                ..AlbumChange::default()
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
    let set_right = AlbumChange {
        album: FieldChange::Set("Right".into()),
        ..AlbumChange::default()
    };
    library.correct(&[one.id], &set_right).expect("corrected");

    // Another tag in the file: the library keeps what it was told.
    write_tagged_wav(&path, 3_000, "One", "Band", "Still Wrong");
    rescan(&library);
    wait_until("the new tag is read", TIMEOUT, || {
        library
            .file_album(one.id)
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

    let groups = library.duplicate_groups();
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
    assert_eq!(library.duplicate_groups()[0].songs.len(), 2);

    library.unlink(&folded).expect("taken back");
    let back = library.track(copy.id).expect("back");
    assert!(back.favorite && back.rating == 4);
    let kept = library.track(first.id).expect("stays");
    assert!(!kept.favorite && kept.rating == 0, "{kept:?}");
    rescan(&library);
    assert!(library.track(copy.id).is_some(), "it stays after a scan");
    assert_eq!(library.duplicate_groups()[0].songs.len(), 3);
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
            &AlbumChange {
                album: FieldChange::Set("Right".into()),
                ..AlbumChange::default()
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
