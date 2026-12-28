//! The app's own copies of the library's database: what they hold, and what the
//! library is after one of them took a damaged database's place or was taken in.
#[path = "library_support.rs"]
mod support;

use oneum::library::Library;
use oneum::library::backup::Search;
use oneum::library::correct::{Change, FieldChange};
use oneum::model::TrackId;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use support::*;

const DAY: i64 = 86_400;

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// A library of five songs of ten seconds: `T1` to `T5` of one album.
fn library(env: &TestEnv) -> (Arc<Library>, Vec<TrackId>) {
    for i in 1..=5u32 {
        write_tagged_wav(
            &env.music().join(format!("앨범/곡 {i}.wav")),
            10_000 + i * 100,
            &format!("T{i}"),
            "아이유",
            "앨범",
        );
    }
    let (library, _) = env.open_scanned();
    let ids = (1..=5)
        .map(|i| by_title(&library, &format!("T{i}")))
        .collect();
    (library, ids)
}

fn by_title(library: &Library, title: &str) -> TrackId {
    let snapshot = library.snapshot();
    let found = snapshot.tracks.iter().find(|track| track.title == title);
    found.unwrap_or_else(|| panic!("{title}")).id
}

fn lists(library: &Library) -> Vec<(String, Vec<TrackId>)> {
    library
        .playlists()
        .iter()
        .map(|list| {
            let items = library.playlist_items(list.id);
            (
                list.name.clone(),
                items.iter().map(|item| item.track_id).collect(),
            )
        })
        .collect()
}

fn titled(title: &str) -> Change {
    Change {
        title: FieldChange::Set(title.into()),
        ..Change::default()
    }
}

fn saved(name: &str) -> Search {
    Search {
        name: name.into(),
        query: "fav:yes".into(),
    }
}

/// Everything of the listener's that a library can lose.
fn listened(library: &Library, ids: &[TrackId]) {
    library.set_favorite(&[ids[0], ids[1]], true).unwrap();
    library.set_rating(&[ids[1]], 4).unwrap();
    library.try_record_play(ids[2], now() - 3 * DAY).unwrap();
    library.correct(&[ids[3]], &titled("고친 제목")).unwrap();
    library
        .try_set_resume_point(ids[4], Some(7_000), now() - 2 * DAY)
        .unwrap();
    let list = library.create_playlist("드라이브").unwrap();
    library.add_to_playlist(list, &[ids[1], ids[0]]).unwrap();
}

/// A copy is made when it is time for one, of a library that holds something.
#[test]
fn a_copy_is_made_once_a_day_of_a_library_that_holds_something() {
    let env = TestEnv::new();
    let empty = env.open();
    assert_eq!(empty.back_up_if_due(now(), Vec::new).unwrap(), None);
    empty.shutdown();
    drop(empty);
    let (library, _) = library(&env);
    let first = library.back_up_if_due(now(), Vec::new).unwrap();
    assert!(first.is_some());
    assert_eq!(library.back_up_if_due(now(), Vec::new).unwrap(), None);
    let next = library.back_up_if_due(now() + DAY, Vec::new).unwrap();
    assert!(next.is_some());
    assert_eq!(library.backups().len(), 2);
    library.shutdown();
}

/// The database is damaged: the library is what it was when the newest copy was made,
/// with its folders, and the start tells of what day that is.
#[test]
fn a_damaged_library_comes_back_from_its_copy() {
    let env = TestEnv::new();
    let (before, ids) = library(&env);
    listened(&before, &ids);
    let made = now() - DAY;
    before.back_up(made, &[saved("Loved")]).unwrap();
    let was = lists(&before);
    before.shutdown();
    drop(before);
    for file in fs::read_dir(env.paths().data_dir).unwrap() {
        let file = file.unwrap();
        if file.file_type().unwrap().is_file() {
            fs::write(file.path(), vec![0x5a_u8; 8192]).unwrap();
        }
    }

    let (library, report) = Library::open(env.paths()).unwrap();
    assert!(report.recovered_corrupt_db.is_some());
    assert_eq!(report.restored_from, Some(made));
    assert_eq!(library.roots().len(), 1);
    assert_eq!(library.snapshot().len(), 5);
    assert_eq!(lists(&library), was);
    assert!(library.track(ids[0]).unwrap().favorite);
    assert_eq!(library.track(ids[1]).unwrap().rating, 4);
    assert_eq!(library.track(ids[2]).unwrap().play_count, 1);
    assert_eq!(library.track(ids[3]).unwrap().title, "고친 제목");
    assert_eq!(library.resume_point(ids[4]), Some(7_000));
    // A scan finds the same songs, not new ones.
    rescan(&library);
    assert_eq!(library.snapshot().len(), 5);
    assert!(library.track(ids[0]).unwrap().favorite);
    library.shutdown();
}

/// A copy taken in brings back what is gone since, and nothing of what came since goes.
#[test]
fn a_copy_that_is_taken_in_brings_back_what_is_gone() {
    let env = TestEnv::new();
    let (library, ids) = library(&env);
    listened(&library, &ids);
    let backup = library.back_up(now() - DAY, &[saved("Loved")]).unwrap();

    // What was there goes, by mistake; and something new comes.
    library.set_favorite(&[ids[0], ids[1]], false).unwrap();
    library.set_rating(&[ids[1]], 0).unwrap();
    let file = library.correct(&[ids[3]], &titled("T4")).unwrap();
    assert_eq!(file.before.len(), 1);
    library.set_resume_point(ids[4], None);
    let list = library.playlists()[0].id;
    library.delete_playlist(list).unwrap();
    library.set_favorite(&[ids[4]], true).unwrap();
    library.correct(&[ids[0]], &titled("새 제목")).unwrap();
    let rain = library.create_playlist("비").unwrap();
    library.add_to_playlist(rain, &[ids[2]]).unwrap();

    let bytes = fs::read(&backup.path).unwrap();
    let result = library.bring_back(&backup).unwrap();
    assert_eq!((result.matched, result.unmatched), (5, 0));
    assert_eq!((result.playlists, result.corrected), (1, 1));
    assert_eq!(result.places, 1);
    assert_eq!(result.searches, [saved("Loved")]);
    assert!(
        ids[..2]
            .iter()
            .all(|id| library.track(*id).unwrap().favorite)
    );
    assert_eq!(library.track(ids[1]).unwrap().rating, 4);
    assert_eq!(library.track(ids[2]).unwrap().play_count, 1);
    assert_eq!(library.track(ids[3]).unwrap().title, "고친 제목");
    assert_eq!(library.resume_point(ids[4]), Some(7_000));
    // The player's host is told of the place.
    let places = library.take_places_brought();
    assert_eq!(places.len(), 1);
    assert_eq!((places[0].0, places[0].1), (ids[4], 7_000));
    assert!(library.take_places_brought().is_empty());
    assert_eq!(
        lists(&library),
        [
            ("비".to_string(), vec![ids[2]]),
            ("드라이브".to_string(), vec![ids[1], ids[0]])
        ]
    );
    // What came since.
    assert!(library.track(ids[4]).unwrap().favorite);
    assert_eq!(library.track(ids[0]).unwrap().title, "새 제목");
    // The songs that show carry it too, and the search finds them by it.
    assert_eq!(by_title(&library, "고친 제목"), ids[3]);

    // Again: nothing more. The copy was only read, and nothing lies beside it.
    let again = library.bring_back(&backup).unwrap();
    assert_eq!((again.playlists, again.corrected, again.places), (0, 0, 0));
    assert_eq!(fs::read(&backup.path).unwrap(), bytes);
    let beside = fs::read_dir(backup.path.parent().unwrap()).unwrap().count();
    assert_eq!(beside, 1);
    library.shutdown();
}

/// Songs are found where they lie now: a folder of the album was given another name,
/// and two music folders have songs of the same names.
#[test]
fn a_copy_finds_its_songs_where_they_lie_now() {
    let env = TestEnv::new();
    let (library, ids) = library(&env);
    let second = env.dir.path().join("other/music");
    write_tagged_wav(&second.join("앨범/곡 1.wav"), 9_000, "O1", "O", "O");
    library.add_folder(&second).unwrap();
    wait_scan(&library);
    let other = by_title(&library, "O1");
    library.set_rating(&[ids[0]], 5).unwrap();
    library.set_rating(&[other], 2).unwrap();
    library.set_rating(&[ids[1]], 3).unwrap();
    let backup = library.back_up(now(), &[]).unwrap();
    library.set_rating(&[ids[0], ids[1], other], 0).unwrap();
    move_to(env.music().join("앨범"), env.music().join("새 이름"));
    rescan(&library);
    let moved: PathBuf = library.track(ids[1]).unwrap().path.clone();
    assert!(moved.ends_with("새 이름/곡 2.wav"), "{moved:?}");

    let result = library.bring_back(&backup).unwrap();
    assert_eq!((result.matched, result.ambiguous), (6, 0));
    assert_eq!(library.track(ids[0]).unwrap().rating, 5);
    assert_eq!(library.track(ids[1]).unwrap().rating, 3);
    assert_eq!(library.track(other).unwrap().rating, 2);
    library.shutdown();
}

/// Folders were taken out of the library and added again (their songs are new ones
/// then): what a copy from before knew of them comes back.
#[test]
fn what_went_with_a_removed_folder_comes_back() {
    let env = TestEnv::new();
    let (library, ids) = library(&env);
    listened(&library, &ids);
    let backup = library.back_up(now(), &[]).unwrap();
    let root = library.roots()[0].id;
    library.remove_folder(root).unwrap();
    library.add_folder(&env.music()).unwrap();
    wait_scan(&library);
    assert!(!library.track(by_title(&library, "T1")).unwrap().favorite);

    let result = library.bring_back(&backup).unwrap();
    assert_eq!(result.matched, 5);
    assert!(library.track(by_title(&library, "T1")).unwrap().favorite);
    let four = by_title(&library, "고친 제목");
    assert_eq!(library.file_text(four).unwrap().title, "T4");
    // (The playlist itself had stayed, without its songs: it is another list than the
    // one that comes back.)
    let list = lists(&library).pop().unwrap();
    assert_eq!(list.0, "드라이브 (2)");
    assert_eq!(list.1, [by_title(&library, "T2"), by_title(&library, "T1")]);
    library.shutdown();
}

/// A copy that is damaged is told as such, and nothing changes.
#[test]
fn a_damaged_copy_is_not_taken_in() {
    let env = TestEnv::new();
    let (library, _) = library(&env);
    let backup = library.back_up(now(), &[]).unwrap();
    fs::write(&backup.path, vec![0x5a_u8; 8192]).unwrap();
    assert!(library.bring_back(&backup).is_err());
    assert_eq!(library.snapshot().len(), 5);
    let gone = oneum::storage::backups::Backup {
        path: backup.path.with_file_name("library-1.db"),
        ..backup
    };
    assert!(library.bring_back(&gone).is_err());
    library.shutdown();
}
