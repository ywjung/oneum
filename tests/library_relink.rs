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

/// The place the listener left off in a long song goes with a link like the plays: the
/// player's host, which read the places once at the start, has it under the file's
/// track at once, and so has the database. Taken back, it is the song's again.
#[test]
fn the_place_left_off_in_a_song_follows_a_link() {
    use oneum::app::host::LibraryHost;
    use oneum::playback::PlayerHost;
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(
        &music.join("old/book.wav"),
        12_000,
        "The Book",
        "Reader",
        "Album",
    );
    write_wav_of(
        &music.join("new/book.wav"),
        14_000,
        30,
        &[("INAM", "The Book"), ("IART", "Reader"), ("IPRD", "Again")],
    );
    let (library, _) = env.open_scanned();
    library.fill_sound_prints();
    let (old, new) = {
        let snapshot = library.snapshot();
        let of = |album: &str| {
            snapshot
                .tracks
                .iter()
                .find(|t| t.title == "The Book" && t.album == album)
                .cloned()
                .unwrap()
        };
        (of("Album"), of("Again"))
    };
    library.set_favorite(&[old.id], true).unwrap();
    library.set_resume_point(old.id, Some(2_400_000));
    let host = LibraryHost::new(library.clone(), || {});
    assert_eq!(host.resume_point(old.id), Some(2_400_000));
    fs::remove_file(music.join("old/book.wav")).unwrap();
    rescan(&library);

    let linked = library.link_missing(old.id, new.id).unwrap();
    assert_eq!(library.resume_point(new.id), Some(2_400_000));
    assert_eq!(host.resume_point(new.id), Some(2_400_000));
    // Left off further on in the file: one place, the file's.
    host.set_resume_point(new.id, Some(2_500_000));
    host.flush();
    assert_eq!(host.resume_point(new.id), Some(2_500_000));
    assert_eq!(library.resume_point(new.id), Some(2_500_000));
    // Heard to its end: no place is left, and the old one does not come back.
    host.set_resume_point(new.id, None);
    host.flush();
    assert_eq!(host.resume_point(new.id), None);
    assert_eq!(library.resume_point(new.id), None);

    library.unlink(&linked).unwrap();
    assert_eq!(library.resume_point(old.id), Some(2_400_000));
    assert_eq!(library.resume_point(new.id), None);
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

/// The file a song was linked to by hand, moved afterwards to where the song's own
/// file was: the scan takes it for the file that was there before (the same size and
/// tags), so the song is that file, with what was done with it, and the link is not
/// taken back. (Taking it back wiped out the song's heart, stars and plays.)
#[test]
fn a_link_stays_when_its_file_was_moved_to_where_the_song_was() {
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
    fs::remove_file(music.join("old/song.wav")).unwrap();
    rescan(&library);
    let linked = library.link_missing(old.id, new.id).unwrap();

    fs::rename(music.join("new/song.wav"), music.join("old/song.wav")).unwrap();
    rescan(&library);
    let moved = library.track(new.id).expect("the row went with its file");
    assert_eq!(moved.path, music.join("old/song.wav"));
    assert!(moved.available);

    assert!(matches!(
        library.unlink(&linked),
        Err(LibraryError::NotFound)
    ));
    let kept = library.track(new.id).unwrap();
    assert_eq!((kept.favorite, kept.rating, kept.play_count), (true, 4, 2));
    assert!(library.track(old.id).is_none());
    assert!(library.missing_tracks().is_empty());
}

/// A link whose song's music folder left the library since cannot be taken back (the
/// song would have gone with its folder): that is said at once, and the file keeps
/// what it took over. (The database turned the song down each time, and the app
/// offered to try again for as long as it ran.)
#[test]
fn a_link_cannot_be_taken_back_once_the_songs_folder_is_gone() {
    let env = TestEnv::new();
    let first = env.music();
    let second = env.dir.path().join("more music");
    write_tagged_wav(
        &first.join("song.wav"),
        12_000,
        "The Song",
        "Artist",
        "Album",
    );
    write_tagged_wav(&first.join("other.wav"), 8_000, "Other", "Artist", "Album");
    write_wav_of(
        &second.join("song.wav"),
        14_000,
        30,
        &[("INAM", "The Song"), ("IART", "Artist"), ("IPRD", "Live")],
    );
    let library = env.open();
    let first_root = library.add_folder(&first).unwrap();
    wait_scan(&library);
    library.add_folder(&second).unwrap();
    wait_scan(&library);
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
    library.set_rating(&[old.id], 4).unwrap();
    library.record_play(old.id);
    fs::remove_file(first.join("song.wav")).unwrap();
    rescan(&library);
    let linked = library.link_missing(old.id, new.id).unwrap();

    library.remove_folder(first_root).unwrap();
    assert!(matches!(
        library.unlink(&linked),
        Err(LibraryError::NotFound)
    ));
    let kept = library.track(new.id).unwrap();
    assert_eq!((kept.rating, kept.play_count), (4, 1));
    assert!(library.track(old.id).is_none());
}

/// A song of a sheet (a disc image and its cue sheet) whose image went while the
/// sheet stayed (the disc split into a file per song, say) can be linked by hand to
/// the file it went to. (The sheet being there was taken for the song being back, so
/// the link was never made.)
#[test]
fn a_sheet_song_left_without_its_image_can_be_linked() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(
        &music.join("Live/image.wav"),
        6_000,
        "Whole Concert",
        "Image Artist",
        "Image Album",
    );
    fs::write(
        music.join("Live/image.cue"),
        "PERFORMER \"Image Artist\"\nTITLE \"Image Album\"\nFILE \"image.wav\" WAVE\n\
         \x20 TRACK 01 AUDIO\n    TITLE \"First\"\n    INDEX 01 00:00:00\n\
         \x20 TRACK 02 AUDIO\n    TITLE \"Second\"\n    INDEX 01 00:02:00\n",
    )
    .unwrap();
    let (library, _) = env.open_scanned();
    let second = by_title(&library, "Second");
    library.set_rating(&[second.id], 5).unwrap();

    write_tagged_wav(
        &music.join("Split/02 Second.wav"),
        4_100,
        "Second",
        "Image Artist",
        "Image Album",
    );
    fs::remove_file(music.join("Live/image.wav")).unwrap();
    rescan(&library);
    let missing: Vec<TrackId> = library.missing_tracks().iter().map(|t| t.id).collect();
    assert_eq!(missing, [second.id]);
    let split = library
        .snapshot()
        .tracks
        .iter()
        .find(|t| t.path == music.join("Split/02 Second.wav"))
        .cloned()
        .expect("the split file is in the library");
    assert!(
        library
            .relink_candidates(second.id)
            .iter()
            .any(|candidate| candidate.track.id == split.id)
    );

    library
        .link_missing(second.id, split.id)
        .expect("linked while the sheet is still there");
    assert_eq!(library.track(split.id).unwrap().rating, 5);
    assert!(library.track(second.id).is_none());
}

/// A missing song whose folder cannot be opened any more (its rights were taken
/// away): that its file cannot be looked at is not taken for its being back, and it
/// is linked as asked. (Each try started a scan of every folder and failed.)
#[cfg(unix)]
#[test]
fn a_song_whose_folder_cannot_be_opened_can_still_be_linked() {
    use std::os::unix::fs::PermissionsExt;
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(
        &music.join("sub/song.wav"),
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
    let of = |album: &str| {
        library
            .snapshot()
            .tracks
            .iter()
            .find(|t| t.title == "The Song" && t.album == album)
            .cloned()
            .unwrap()
    };
    let (old, new) = (of("Album"), of("Live"));
    library.set_rating(&[old.id], 4).unwrap();
    fs::remove_file(music.join("sub/song.wav")).unwrap();
    rescan(&library);

    let sub = music.join("sub");
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o000)).unwrap();
    let linked = library.link_missing(old.id, new.id);
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o755)).unwrap();
    linked.expect("linked though its folder could not be opened");
    assert_eq!(library.track(new.id).unwrap().rating, 4);
}

/// The songs played last are told from memory: a song that was taken into another one
/// is among them as that one, where its last play puts it, and as itself again when
/// that is taken back; what the database says at the next start is no news.
#[test]
fn what_was_played_last_follows_a_song_that_was_taken_into_another() {
    let env = TestEnv::new();
    let music = env.music();
    for (name, title) in [
        ("a/song.wav", "Song"),
        ("b/song.wav", "Song"),
        ("o.wav", "Other"),
    ] {
        write_tagged_wav(&music.join(name), 1000, title, "Band", "Album");
    }
    let (library, _) = env.open_scanned();
    let at = |name: &str| {
        let path = music.join(name);
        let snapshot = library.snapshot();
        let track = snapshot.tracks.iter().find(|t| t.path.ends_with(&path));
        track.unwrap_or_else(|| panic!("no {name}")).id
    };
    let (keep, copy, other) = (at("a/song.wav"), at("b/song.wav"), at("o.wav"));
    library.try_record_play(keep, 1_700_000_000).unwrap();
    library.try_record_play(other, 1_700_000_100).unwrap();
    library.try_record_play(copy, 1_700_000_200).unwrap();
    assert_eq!(library.recent_plays(10), [copy, other, keep]);

    let folded = library.fold_copy(copy, keep).unwrap();
    assert_eq!(library.recent_plays(10), [keep, other]);
    library.unlink(&folded).unwrap();
    assert_eq!(library.recent_plays(10), [copy, other, keep]);

    // The other way round: the copy that stays was played last already.
    let folded = library.fold_copy(keep, copy).unwrap();
    assert_eq!(library.recent_plays(10), [copy, other]);
    library.unlink(&folded).unwrap();

    // A file that was played and was moved to a place where it is met as a new one.
    library
        .add_to_playlist(library.create_playlist("Mix").unwrap(), &[other])
        .unwrap();
    fs::remove_file(music.join("o.wav")).unwrap();
    rescan(&library);
    library.debug_forget_recently_added();
    write_tagged_wav(&music.join("c/o.wav"), 1000, "Other", "Band", "Album");
    rescan(&library);
    assert_eq!(library.recent_plays(10), [copy, at("c/o.wav"), keep]);

    let before = library.recent_plays(10);
    library.shutdown();
    drop(library);
    assert_eq!(env.open().recent_plays(10), before);
}

/// A copy that was taken out and cannot be put back (the song that took it over has
/// left the library since) stays out: its file is still one a scan passes by. (The
/// attempt alone made the next scan take the file in as a new song.)
#[test]
fn a_copy_that_cannot_be_put_back_stays_out() {
    let env = TestEnv::new();
    let music = env.music();
    for name in ["a/song.wav", "b/song.wav"] {
        write_tagged_wav(&music.join(name), 1000, "Song", "Band", "Album");
    }
    write_tagged_wav(&music.join("other.wav"), 1100, "Other", "Band", "Album");
    let (library, _) = env.open_scanned();
    let snapshot = library.snapshot();
    let copies: Vec<i64> = snapshot
        .tracks
        .iter()
        .filter(|t| t.title == "Song")
        .map(|t| t.id)
        .collect();
    let folded = library.fold_copy(copies[0], copies[1]).unwrap();
    library.remove_tracks(&[copies[1]]).unwrap();

    assert!(library.unlink(&folded).is_err());
    rescan(&library);
    assert_eq!(library.snapshot().len(), 1, "only the other song");
}

/// The same title and artist in another Unicode form (a tag written on a Mac may have
/// its Hangul decomposed) are the same title and artist.
#[test]
fn a_missing_song_is_offered_the_same_title_in_another_unicode_form() {
    use unicode_normalization::UnicodeNormalization;
    let decomposed = |text: &str| -> String { text.nfd().collect() };
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("old.wav"), 1000, "밤편지", "아이유", "Palette");
    write_tagged_wav(
        &music.join("new.wav"),
        1300,
        &decomposed("밤편지"),
        &decomposed("아이유"),
        "Best",
    );
    write_tagged_wav(&music.join("stays.wav"), 1100, "Other", "Band", "Album");
    let (library, _) = env.open_scanned();
    let song = by_title(&library, "밤편지");
    library.set_favorite(&[song.id], true).unwrap();
    fs::remove_file(music.join("old.wav")).unwrap();
    rescan(&library);
    assert_eq!(library.missing_tracks().len(), 1);
    let offered: Vec<Likeness> = library
        .relink_candidates(song.id)
        .iter()
        .map(|candidate| candidate.likeness)
        .collect();
    assert_eq!(offered, [Likeness::SameTitle]);
}

/// An album whose songs go one by one into those of another (missing ones linked to a new
/// copy with another album name, copies taken out of the library) is that album from then
/// on: what is kept under its key (a pin in the sidebar) is told where it went, as when a
/// scan or the removal of a folder hands the songs over.
#[test]
fn an_album_taken_into_another_song_by_song_is_told_as_that_one() {
    for missing in [true, false] {
        let env = TestEnv::new();
        let music = env.music();
        for (name, millis) in [("One", 1000), ("Two", 1200)] {
            let old = music.join(format!("old/{name}.wav"));
            write_tagged_wav(&old, millis, name, "Band", "Album");
            let new = music.join(format!("new/{name}.wav"));
            write_tagged_wav(&new, millis + 100, name, "Band", "Album (Remaster)");
        }
        let (library, _) = env.open_scanned();
        let songs = |album: &str| -> Vec<Arc<Track>> {
            let mut songs = library.snapshot().tracks.clone();
            songs.retain(|t| t.album == album);
            songs.sort_by(|a, b| a.title.cmp(&b.title));
            songs
        };
        let (old, new) = (songs("Album"), songs("Album (Remaster)"));
        if missing {
            let ids: Vec<TrackId> = old.iter().map(|t| t.id).collect();
            library.set_favorite(&ids, true).unwrap();
            for song in &old {
                fs::remove_file(&song.path).unwrap();
            }
            rescan(&library);
            assert_eq!(library.missing_tracks().len(), 2);
        }
        let take = |nth: usize| match missing {
            true => library.link_missing(old[nth].id, new[nth].id).unwrap(),
            false => library.fold_copy(old[nth].id, new[nth].id).unwrap(),
        };
        take(0);
        assert_eq!(library.take_albums_gone(), [], "a song of it is left");
        take(1);
        assert_eq!(
            library.take_albums_gone(),
            [(old[0].album_key, new[0].album_key)]
        );
    }
}
