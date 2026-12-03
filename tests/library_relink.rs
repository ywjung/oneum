//! A song whose file is gone, the files it may have gone to, and linking it to one of
//! them by hand (`library::relink`).

#[path = "library_support.rs"]
mod support;

use oneum::library::relink::Likeness;
use oneum::library::{Library, LibraryError};
use oneum::model::{Track, TrackId};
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

fn listed(library: &Library, playlist: i64) -> Vec<TrackId> {
    library
        .playlist_items(playlist)
        .iter()
        .map(|item| item.track_id)
        .collect()
}

/// (A song stays in the library without its file when the listener did something
/// with it.)
fn kept_missing(library: &Library, id: TrackId) {
    library.set_favorite(&[id], true).unwrap();
}

/// What a missing song is offered: the files that hold the same sound first (two of
/// them here, which is why the scan linked neither), then a file with its title by
/// its artist. A file of its length and format with another sound is not offered.
#[test]
fn a_missing_song_is_offered_the_files_it_may_have_gone_to() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(
        &music.join("old/song.wav"),
        12_000,
        "The Song",
        "Artist",
        "Album",
    );
    write_tagged_wav(
        &music.join("old/other.wav"),
        9_000,
        "Unrelated",
        "Someone",
        "Else",
    );
    let (library, _) = env.open_scanned();
    library.fill_sound_prints();
    let song = by_title(&library, "The Song");
    kept_missing(&library, song.id);
    assert!(library.missing_tracks().is_empty());
    assert!(
        library.relink_candidates(song.id).is_empty(),
        "it is not missing"
    );

    fs::remove_file(music.join("old/song.wav")).unwrap();
    // Two copies of the same sound under other tags, in other places.
    write_tagged_wav(
        &music.join("new/a.wav"),
        12_000,
        "Song (Copy A)",
        "Artist",
        "Album",
    );
    write_tagged_wav(
        &music.join("new/b.wav"),
        12_000,
        "Song (Copy B)",
        "Artist",
        "Best Of",
    );
    // The same length and format, another sound, another name.
    write_wav_of(
        &music.join("new/c.wav"),
        12_000,
        20,
        &[("INAM", "Something Else"), ("IART", "Artist")],
    );
    // Its title by its artist, another length.
    write_wav_of(
        &music.join("new/d.wav"),
        15_000,
        30,
        &[("INAM", "the song"), ("IART", "ARTIST"), ("IPRD", "Live")],
    );
    rescan(&library);

    let missing: Vec<TrackId> = library.missing_tracks().iter().map(|t| t.id).collect();
    assert_eq!(missing, [song.id], "the scan linked it to neither copy");
    assert_eq!(library.missing_count(), 1);
    assert!(library.is_missing_song(song.id));
    assert!(!library.is_missing_song(by_title(&library, "Unrelated").id));
    let offered: Vec<(String, Likeness)> = library
        .relink_candidates(song.id)
        .iter()
        .map(|c| (c.track.title.clone(), c.likeness))
        .collect();
    assert_eq!(
        offered,
        [
            ("Song (Copy A)".to_string(), Likeness::SameSound),
            ("Song (Copy B)".to_string(), Likeness::SameSound),
            ("the song".to_string(), Likeness::SameTitle),
        ]
    );
    // (The same whether or not the prints of the new files were made yet.)
    library.fill_sound_prints();
    assert_eq!(library.relink_candidates(song.id).len(), 3);
}

/// A missing song of whose file no print could be made (silence alone) is offered
/// the files of its shape, as what they are: alike in shape, the sound not known.
#[test]
fn without_a_print_a_song_is_offered_the_files_of_its_shape() {
    let env = TestEnv::new();
    let music = env.music();
    let silent = music.join("old/silent.wav");
    write_tagged_wav(&silent, 12_000, "Quiet", "Artist", "Album");
    let mut bytes = fs::read(&silent).unwrap();
    let data_at = bytes.len() - 12 * 8_000 * 2;
    bytes[data_at..].fill(0);
    fs::write(&silent, bytes).unwrap();
    let (library, _) = env.open_scanned();
    library.fill_sound_prints();
    let quiet = by_title(&library, "Quiet");
    kept_missing(&library, quiet.id);

    fs::remove_file(&silent).unwrap();
    write_tagged_wav(
        &music.join("new/loud.wav"),
        12_000,
        "Loud",
        "Other",
        "Album",
    );
    write_tagged_wav(
        &music.join("new/long.wav"),
        13_000,
        "Long",
        "Other",
        "Album",
    );
    rescan(&library);

    let offered: Vec<(String, Likeness)> = library
        .relink_candidates(quiet.id)
        .iter()
        .map(|c| (c.track.title.clone(), c.likeness))
        .collect();
    assert_eq!(offered, [("Loud".to_string(), Likeness::SameShape)]);
}

/// What is not a missing song: a song of a folder that is away (it comes back with
/// its folder), and a song whose file is back where it was though no scan has seen
/// it yet. Neither is handed over to another file.
#[test]
fn a_song_that_will_come_back_is_not_linked_away() {
    let env = TestEnv::new();
    let music = env.music();
    let elsewhere = env.dir.path().join("drive");
    write_tagged_wav(&music.join("a.wav"), 12_000, "Stays", "Artist", "Album");
    write_tagged_wav(
        &elsewhere.join("b.wav"),
        12_000,
        "On the Drive",
        "Artist",
        "Album",
    );
    write_tagged_wav(&music.join("c.wav"), 9_000, "Comes Back", "Artist", "Album");
    let (library, _) = env.open_scanned();
    library.add_folder(&elsewhere).unwrap();
    wait_scan(&library);
    library.fill_sound_prints();
    let stays = by_title(&library, "Stays");
    let on_drive = by_title(&library, "On the Drive");
    let comes_back = by_title(&library, "Comes Back");
    kept_missing(&library, on_drive.id);
    kept_missing(&library, comes_back.id);

    // The drive is unplugged: its song cannot be played, and is not missing.
    let parked = env.dir.path().join("parked");
    fs::rename(&elsewhere, &parked).unwrap();
    rescan(&library);
    assert!(!library.track(on_drive.id).unwrap().available);
    assert!(library.missing_tracks().is_empty());
    assert!(library.relink_candidates(on_drive.id).is_empty());
    assert!(matches!(
        library.link_missing(on_drive.id, stays.id),
        Err(LibraryError::NotFound)
    ));
    fs::rename(&parked, &elsewhere).unwrap();
    rescan(&library);
    assert!(library.track(on_drive.id).unwrap().available);

    // A file that went and came back before a scan saw it come: asked to link the
    // song to another file, the library looks again, and the song is there.
    let aside = env.dir.path().join("c.wav");
    fs::rename(music.join("c.wav"), &aside).unwrap();
    rescan(&library);
    assert_eq!(library.missing_tracks().len(), 1);
    fs::rename(&aside, music.join("c.wav")).unwrap();
    assert!(matches!(
        library.link_missing(comes_back.id, stays.id),
        Err(LibraryError::NotFound)
    ));
    wait_scan(&library);
    let back = library
        .track(comes_back.id)
        .expect("it was not handed over");
    assert!(back.available && back.favorite);
    assert!(library.missing_tracks().is_empty());
    assert!(!library.track(stays.id).unwrap().favorite);
}

/// Linking by hand: the file that is chosen takes over the heart, the stars, the
/// plays and the place in a playlist, and the missing song is gone. Taken back, the
/// song is missing again with all of it, and the file is as it was; what was done
/// with the file in between stays.
#[test]
fn a_link_made_by_hand_moves_the_marks_and_can_be_taken_back() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(
        &music.join("old/song.wav"),
        12_000,
        "The Song",
        "Artist",
        "Album",
    );
    write_tagged_wav(
        &music.join("old/first.wav"),
        8_000,
        "First",
        "Artist",
        "Album",
    );
    write_wav_of(
        &music.join("new/song.wav"),
        14_000,
        30,
        &[
            ("INAM", "The Song"),
            ("IART", "Artist"),
            ("IPRD", "Remaster"),
        ],
    );
    let (library, _) = env.open_scanned();
    library.fill_sound_prints();
    let first = by_title(&library, "First");
    let (old, new) = {
        let snapshot = library.snapshot();
        let of = |album: &str| {
            snapshot
                .tracks
                .iter()
                .find(|t| t.title == "The Song" && t.album == album)
                .cloned()
                .unwrap()
        };
        (of("Album"), of("Remaster"))
    };
    library.set_favorite(&[old.id], true).unwrap();
    library.set_rating(&[old.id], 4).unwrap();
    library.record_play(old.id);
    library.record_play(old.id);
    library.record_play(new.id);
    let playlist = library.create_playlist("Mix").unwrap();
    library
        .add_to_playlist(playlist, &[first.id, old.id, first.id])
        .unwrap();
    fs::remove_file(music.join("old/song.wav")).unwrap();
    rescan(&library);
    assert_eq!(library.missing_tracks().len(), 1);
    assert_eq!(
        library.relink_candidates(old.id)[0].likeness,
        Likeness::SameTitle
    );

    // What cannot be linked: a song that is there, a file that is not, itself.
    for (gone, to) in [
        (new.id, first.id),
        (old.id, old.id),
        (old.id, 9_999),
        (9_999, new.id),
    ] {
        assert!(
            matches!(library.link_missing(gone, to), Err(LibraryError::NotFound)),
            "{gone} to {to}"
        );
    }

    let linked = library.link_missing(old.id, new.id).unwrap();
    assert_eq!(
        (linked.gone, linked.kept, linked.title.as_str()),
        (old.id, new.id, "The Song")
    );
    assert!(library.track(old.id).is_none());
    assert!(library.missing_tracks().is_empty());
    let kept = library.track(new.id).unwrap();
    assert_eq!((kept.favorite, kept.rating, kept.play_count), (true, 4, 3));
    assert_eq!(kept.album, "Remaster", "the file stays what it is");
    assert_eq!(listed(&library, playlist), [first.id, new.id, first.id]);

    // The file is played once more before the link is taken back.
    library.record_play(new.id);
    library.unlink(&linked).unwrap();
    let back = library.track(old.id).expect("the song is back");
    assert!(!back.available);
    assert_eq!((back.favorite, back.rating, back.play_count), (true, 4, 2));
    assert_eq!(back.added_at, old.added_at);
    let kept = library.track(new.id).unwrap();
    assert_eq!((kept.favorite, kept.rating, kept.play_count), (false, 0, 2));
    assert_eq!(listed(&library, playlist), [first.id, old.id, first.id]);
    assert_eq!(library.missing_tracks().len(), 1);
    assert_eq!(
        library.relink_candidates(old.id).len(),
        1,
        "and can be linked again"
    );
    // Taken back once.
    assert!(matches!(
        library.unlink(&linked),
        Err(LibraryError::NotFound)
    ));

    // All of it is in the database: after a new start nothing differs.
    drop(library);
    let library = env.open();
    let back = library.track(old.id).unwrap();
    assert_eq!((back.favorite, back.rating, back.play_count), (true, 4, 2));
    assert_eq!(library.track(new.id).unwrap().play_count, 2);
    assert_eq!(listed(&library, playlist), [first.id, old.id, first.id]);

    // Linked again and left so: that too is kept.
    let linked = library.link_missing(old.id, new.id).unwrap();
    drop(library);
    let library = env.open();
    assert!(library.track(old.id).is_none());
    assert_eq!(library.track(new.id).unwrap().play_count, 4);
    assert!(
        matches!(library.unlink(&linked), Err(LibraryError::NotFound)),
        "a link is taken back in the run it was made in"
    );
}

/// A file chosen in the window that is gone by the time the link is asked for (taken
/// away after the window listed it) is not linked: the song stays missing with what
/// was done with it, and the scan that is asked for finds the file gone.
#[test]
fn a_file_that_went_after_it_was_offered_is_not_linked() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(
        &music.join("old/song.wav"),
        12_000,
        "The Song",
        "Artist",
        "Album",
    );
    write_wav_of(
        &music.join("new/song.wav"),
        14_000,
        30,
        &[("INAM", "The Song"), ("IART", "Artist"), ("IPRD", "Live")],
    );
    let (library, _) = env.open_scanned();
    let old = library
        .snapshot()
        .tracks
        .iter()
        .find(|t| t.title == "The Song" && t.album == "Album")
        .cloned()
        .unwrap();
    library.set_rating(&[old.id], 5).unwrap();
    library.record_play(old.id);
    fs::remove_file(music.join("old/song.wav")).unwrap();
    rescan(&library);
    let offered = library.relink_candidates(old.id);
    assert_eq!(offered.len(), 1);
    let chosen = offered[0].track.id;

    fs::remove_file(music.join("new/song.wav")).unwrap();
    assert!(matches!(
        library.link_missing(old.id, chosen),
        Err(LibraryError::NotFound)
    ));
    let kept = library
        .track(old.id)
        .expect("still missing, with its record");
    assert_eq!((kept.rating, kept.play_count), (5, 1));
    wait_scan(&library);
    assert!(library.track(chosen).is_none_or(|t| !t.available));
}

/// A link taken back after the song's own file has come back and a scan took it in
/// as a song of its own: what was done with the song goes to that one (its plays,
/// stars, heart and places in playlists), and the file it was linked to is as it was.
#[test]
fn a_link_is_taken_back_to_the_songs_own_file_when_it_came_back() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(
        &music.join("old/song.wav"),
        12_000,
        "The Song",
        "Artist",
        "Album",
    );
    write_tagged_wav(
        &music.join("old/first.wav"),
        8_000,
        "First",
        "Artist",
        "Album",
    );
    write_wav_of(
        &music.join("new/song.wav"),
        14_000,
        30,
        &[("INAM", "The Song"), ("IART", "Artist"), ("IPRD", "Live")],
    );
    let (library, _) = env.open_scanned();
    let first = by_title(&library, "First");
    let (old, new) = {
        let snapshot = library.snapshot();
        let of = |album: &str| {
            snapshot
                .tracks
                .iter()
                .find(|t| t.title == "The Song" && t.album == album)
                .cloned()
                .unwrap()
        };
        (of("Album"), of("Live"))
    };
    library.set_favorite(&[old.id], true).unwrap();
    library.set_rating(&[old.id], 4).unwrap();
    library.record_play(old.id);
    library.record_play(old.id);
    let playlist = library.create_playlist("Mix").unwrap();
    library
        .add_to_playlist(playlist, &[first.id, old.id])
        .unwrap();
    let saved = fs::read(music.join("old/song.wav")).unwrap();
    fs::remove_file(music.join("old/song.wav")).unwrap();
    rescan(&library);
    let linked = library.link_missing(old.id, new.id).unwrap();
    assert_eq!(library.track(new.id).unwrap().play_count, 2);

    // The file comes back where it was, and is scanned in as a song of its own.
    fs::write(music.join("old/song.wav"), saved).unwrap();
    rescan(&library);
    let returned = library
        .snapshot()
        .tracks
        .iter()
        .find(|t| t.path == music.join("old/song.wav"))
        .cloned()
        .expect("the file is in the library again");
    assert_eq!(returned.play_count, 0);

    library.unlink(&linked).expect("taken back");
    let back = library.track(returned.id).unwrap();
    assert!(back.available);
    assert_eq!((back.favorite, back.rating, back.play_count), (true, 4, 2));
    let kept = library.track(new.id).unwrap();
    assert_eq!((kept.favorite, kept.rating, kept.play_count), (false, 0, 0));
    assert_eq!(listed(&library, playlist), [first.id, returned.id]);
    assert!(library.missing_tracks().is_empty());
    // Taken back once.
    assert!(matches!(
        library.unlink(&linked),
        Err(LibraryError::NotFound)
    ));
    // And so it stays.
    drop(library);
    let library = env.open();
    let back = library.track(returned.id).unwrap();
    assert_eq!((back.favorite, back.rating, back.play_count), (true, 4, 2));
    assert_eq!(listed(&library, playlist), [first.id, returned.id]);
}
