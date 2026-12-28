//! Copies of the library's database that the app makes by itself, about one a day.
//!
//! They lie beside the database, in `backups/library-<unix seconds>.db`, each a whole
//! database of its own: music folders, songs, favourites, playlists, plays,
//! corrections, places to resume at. A damaged database is replaced by the newest of
//! them that is sound (see `Db::open`), and the listener can bring back what one of
//! them knew (see `library::restore`).
use super::db::{DbError, quick_check, sibling};
use rusqlite::{Connection, OpenFlags, params};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

/// The folder they lie in, beside the database.
const DIR: &str = "backups";
const PREFIX: &str = "library-";
const SUFFIX: &str = ".db";
/// What the name of one that is being made ends with.
const PARTIAL: &str = ".partial";
/// Another one is made when the newest is this old: a little less than a day, so that
/// someone who listens every evening, not always at the same hour, has one of every
/// day.
const EVERY_SECS: i64 = 20 * 3600;
/// How many of the newest are kept.
const NEWEST_KEPT: usize = 3;
/// Beside those the first of each of the latest weeks, so many weeks: what went wrong
/// may be noticed only after days.
const WEEKS_KEPT: usize = 3;
const WEEK_SECS: i64 = 7 * 86_400;
/// One that says it was made later than this from now was made by a wrong clock.
const CLOCK_SLACK_SECS: i64 = 86_400;

/// One of the copies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backup {
    pub path: PathBuf,
    /// Unix seconds.
    pub made_at: i64,
    pub bytes: u64,
}

/// The folder the copies of the database at `db` lie in (it may not exist yet).
pub fn folder_of(db: &Path) -> PathBuf {
    db.with_file_name(DIR)
}

/// The copies there are of the database at `db`, the newest first.
pub fn list(db: &Path) -> Vec<Backup> {
    let Ok(entries) = fs::read_dir(folder_of(db)) else {
        return Vec::new();
    };
    let mut backups: Vec<Backup> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let made_at = name.strip_prefix(PREFIX)?.strip_suffix(SUFFIX)?;
            let there = entry.metadata().ok().filter(fs::Metadata::is_file)?;
            Some(Backup {
                path: entry.path(),
                made_at: made_at.parse().ok()?,
                bytes: there.len(),
            })
        })
        .collect();
    backups.sort_by_key(|backup| std::cmp::Reverse(backup.made_at));
    backups
}

/// Whether it is time for another copy at `now`, with those there are.
pub fn is_due(backups: &[Backup], now: i64) -> bool {
    !backups.iter().any(|backup| {
        (now.saturating_sub(EVERY_SECS)..=now.saturating_add(CLOCK_SLACK_SECS))
            .contains(&backup.made_at)
    })
}

/// Which of the copies made at `made` (in any order) are kept at `now`.
fn kept(made: &[i64], now: i64) -> HashSet<i64> {
    // (One of a clock that was ahead is as good as of no date: it counts as the
    // oldest there is, or it would hold a place among the newest for as long as the
    // clock was ahead.)
    let dated = |made: i64| match made > now.saturating_add(CLOCK_SLACK_SECS) {
        true => i64::MIN,
        false => made,
    };
    let mut newest_first = made.to_vec();
    newest_first.sort_unstable_by_key(|made| std::cmp::Reverse((dated(*made), *made)));
    let mut keep: HashSet<i64> = newest_first.iter().copied().take(NEWEST_KEPT).collect();
    let mut weeks: Vec<(i64, i64)> = Vec::new();
    for &made in &newest_first {
        let week = dated(made).div_euclid(WEEK_SECS);
        match weeks.last_mut() {
            // (Going back in time, the last one met of a week is its first.)
            Some((last, first)) if *last == week => *first = made,
            _ => weeks.push((week, made)),
        }
    }
    keep.extend(weeks.iter().take(WEEKS_KEPT).map(|(_, first)| *first));
    keep
}

/// Copies the database at `db`, which may be in use, and lets go of the copies that
/// are not kept any longer. `notes` are values that are kept with the copy (in its
/// `kv` table), and not in the database itself. Blocking; the library goes on working
/// meanwhile.
pub fn make(db: &Path, now: i64, notes: &[(&str, &str)]) -> Result<Backup, DbError> {
    let folder = folder_of(db);
    fs::create_dir_all(&folder)?;
    remove_left_behind(&folder);
    let path = folder.join(format!("{PREFIX}{now}{SUFFIX}"));
    let partial = sibling(&path, PARTIAL);
    let made = write_copy(db, &partial, notes).and_then(|()| {
        fs::rename(&partial, &path)?;
        Ok(fs::metadata(&path)?.len())
    });
    let bytes = match made {
        Ok(bytes) => bytes,
        Err(error) => {
            // (A disk that is full: what was written of the copy must not keep it so.)
            let _ = fs::remove_file(&partial);
            return Err(error);
        }
    };
    let there = list(db);
    let made: Vec<i64> = there.iter().map(|backup| backup.made_at).collect();
    let keep = kept(&made, now);
    for old in there.iter().filter(|old| !keep.contains(&old.made_at)) {
        if let Err(error) = fs::remove_file(&old.path) {
            tracing::warn!(%error, "an old copy of the library database could not be removed");
        }
    }
    Ok(Backup {
        path,
        made_at: now,
        bytes,
    })
}

/// Half a copy that an interrupted run left.
fn remove_left_behind(folder: &Path) {
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(PREFIX) && name.contains(PARTIAL) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Writes a copy of the database at `db` to `to`, looks whether it is sound, and puts
/// it on the disk.
fn write_copy(db: &Path, to: &Path, notes: &[(&str, &str)]) -> Result<(), DbError> {
    let name = to.to_str().ok_or_else(|| {
        DbError::Io(io::Error::new(
            io::ErrorKind::InvalidFilename,
            "the database folder's path cannot be passed to SQLite",
        ))
    })?;
    {
        // By a connection of its own, which only reads: `VACUUM INTO` reads one
        // consistent state of the database, write-ahead log included, and those that
        // write go on writing.
        let source = Connection::open_with_flags(
            db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        source.busy_timeout(Duration::from_secs(5))?;
        source.execute("VACUUM INTO ?1", params![name])?;
    }
    {
        let copy = Connection::open(to)?;
        // (Nobody else has the file, and it goes if anything here fails.)
        copy.pragma_update_and_check(None, "journal_mode", "MEMORY", |_| Ok(()))?;
        for (key, value) in notes {
            copy.execute(
                "INSERT INTO kv (key, value) VALUES (?1, ?2) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )?;
        }
        let check = quick_check(&copy)?;
        if !check.eq_ignore_ascii_case("ok") {
            return Err(DbError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the copy of the library database is not sound: {check}"),
            )));
        }
    }
    // Opened for writing: Windows only flushes a file through a handle that may write.
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(to)?
        .sync_all()?;
    Ok(())
}

/// Puts a copy of the newest copy that is sound, and of no later version than
/// `latest`, beside the database at `db`, ready to take its place: where that is, and
/// when the copy was made.
pub(super) fn ready_to_take_the_place(db: &Path, latest: u32) -> Option<(PathBuf, i64)> {
    let ready = sibling(db, ".restoring");
    let mut backups = list(db);
    // After them the one from before the last upgrade: older than any of them, but
    // better than nothing (the first of them is made a while after the first start).
    backups.extend(before_upgrades(db));
    for backup in backups {
        match take_up(&backup.path, &ready, latest) {
            Ok(()) => return Some((ready, backup.made_at)),
            Err(error) => {
                tracing::warn!(%error, "a copy of the library database cannot be used");
                let _ = fs::remove_file(&ready);
            }
        }
    }
    None
}

/// Copies `backup` to `ready`, if it is sound and this build can read it.
fn take_up(backup: &Path, ready: &Path, latest: u32) -> Result<(), DbError> {
    match fs::remove_file(ready) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    fs::copy(backup, ready)?;
    {
        let copy = Connection::open(ready)?;
        let check = quick_check(&copy)?;
        let version: u32 = copy.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if !check.eq_ignore_ascii_case("ok") || version == 0 || version > latest {
            return Err(DbError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("version {version}, {check}"),
            )));
        }
    }
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(ready)?
        .sync_all()?;
    Ok(())
}

/// The copies made before upgrades of the database (`<name>.bak-v<N>`, see
/// `Db::open`), the latest first.
fn before_upgrades(db: &Path) -> Vec<Backup> {
    let (Some(folder), Some(name)) = (db.parent(), db.file_name().and_then(|n| n.to_str())) else {
        return Vec::new();
    };
    let prefix = format!("{name}.bak-v");
    let mut copies: Vec<(u32, Backup)> = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let file = entry.file_name().into_string().ok()?;
            let version = file.strip_prefix(&prefix)?.parse().ok()?;
            let there = entry.metadata().ok()?;
            let written = there.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
            let backup = Backup {
                path: entry.path(),
                made_at: i64::try_from(written.as_secs()).ok()?,
                bytes: there.len(),
            };
            Some((version, backup))
        })
        .collect();
    copies.sort_by_key(|(version, _)| std::cmp::Reverse(*version));
    copies.into_iter().map(|(_, backup)| backup).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::test_track;
    use crate::storage::db::{Db, StoredTrack};

    const NOW: i64 = 1_798_000_000;
    const DAY: i64 = 86_400;

    fn stored(path: &str) -> StoredTrack {
        let mut track = test_track(0);
        track.path = PathBuf::from(path);
        track.root_id = None;
        StoredTrack {
            track,
            compilation: false,
            art_from_folder: false,
            correction: None,
        }
    }

    fn with_songs(path: &Path, songs: usize) -> Db {
        let mut db = Db::open(path).unwrap().db;
        let rows: Vec<_> = (0..songs)
            .map(|i| stored(&format!("/m/{i}.flac")))
            .collect();
        db.upsert_tracks(&rows).unwrap();
        db
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .into_iter()
            .flatten()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn damage(path: &Path) {
        fs::write(path, vec![0x5a_u8; 8192]).unwrap();
    }

    /// The copy holds what was written last (still in the write-ahead log), is made
    /// while the database is in use, and keeps the notes that the database does not.
    #[test]
    fn a_copy_is_a_whole_database_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        let db = with_songs(&path, 40);
        db.create_playlist("Drive", 1).unwrap();
        let backup = make(&path, NOW, &[("searches", "[1]")]).unwrap();
        assert_eq!(backup.made_at, NOW);
        assert_eq!(list(&path), std::slice::from_ref(&backup));
        assert_eq!(fs::metadata(&backup.path).unwrap().len(), backup.bytes);
        assert_eq!(names(&folder_of(&path)), ["library-1798000000.db"]);
        assert_eq!(db.kv_get("searches").unwrap(), None);
        drop(db);

        let copy = dir.path().join("elsewhere.db");
        fs::copy(&backup.path, &copy).unwrap();
        let opened = Db::open(&copy).unwrap();
        assert!(opened.recovered_corrupt_db.is_none());
        assert!(opened.migrated_from.is_none());
        assert_eq!(opened.db.load_tracks().unwrap().len(), 40);
        assert_eq!(opened.db.playlists().unwrap().len(), 1);
        assert_eq!(opened.db.kv_get("searches").unwrap().unwrap(), "[1]");
    }

    /// What an interrupted run left does not keep the next copy from being made; and
    /// where none can be made, nothing is left and the database is as it was.
    #[test]
    fn a_copy_is_there_whole_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        let db = with_songs(&path, 3);
        let folder = folder_of(&path);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("library-1798000000.db.partial"), b"half").unwrap();
        fs::write(folder.join("library-1797000000.db.partial"), b"half").unwrap();
        fs::write(folder.join("notes.txt"), b"the listener's own").unwrap();
        assert_eq!(list(&path), []);
        make(&path, NOW, &[]).unwrap();
        assert_eq!(names(&folder), ["library-1798000000.db", "notes.txt"]);

        fs::remove_dir_all(&folder).unwrap();
        fs::write(&folder, b"a file in its place").unwrap();
        assert!(make(&path, NOW, &[]).is_err());
        assert_eq!(list(&path), []);
        assert_eq!(db.load_tracks().unwrap().len(), 3);
    }

    /// One a day; none while there is one of today.
    #[test]
    fn another_copy_is_due_after_a_day() {
        let of = |made_at| Backup {
            path: PathBuf::new(),
            made_at,
            bytes: 1,
        };
        assert!(is_due(&[], NOW));
        assert!(!is_due(&[of(NOW - 60)], NOW));
        assert!(!is_due(&[of(NOW - 19 * 3600), of(NOW - 9 * DAY)], NOW));
        assert!(is_due(&[of(NOW - 21 * 3600)], NOW));
        // A clock that was wrong: a copy "of next year" does not end the copies, and
        // one of a minute ahead is one of now.
        assert!(is_due(&[of(NOW + 300 * DAY)], NOW));
        assert!(!is_due(&[of(NOW + 60)], NOW));
    }

    /// Over months of daily use a handful is kept, and there is always one from
    /// before at least two weeks.
    #[test]
    fn the_copies_thin_out_with_their_age() {
        let mut there: Vec<i64> = Vec::new();
        for day in 0..120 {
            let now = NOW + day * DAY + (day % 5) * 3600;
            there.push(now);
            let keep = kept(&there, now);
            there.retain(|made| keep.contains(made));
            assert!(there.len() <= NEWEST_KEPT + WEEKS_KEPT, "{}", there.len());
            assert!(there.contains(&now));
            if day >= 2 {
                let of_late = there
                    .iter()
                    .filter(|made| now - **made < 3 * DAY + 4 * 3600);
                assert!(of_late.count() >= 3, "day {day}");
            }
            if day >= 21 {
                let oldest = now - there.iter().min().unwrap();
                assert!(
                    (14 * DAY - 4 * 3600..22 * DAY).contains(&oldest),
                    "{oldest}"
                );
            }
        }
        // Copies of a clock that was ahead do not push out the ones of now.
        let wrong: Vec<i64> = (0..5).map(|n| NOW + (400 + n) * DAY).collect();
        let mut there = wrong.clone();
        there.extend([NOW - DAY, NOW]);
        let keep = kept(&there, NOW);
        assert!(keep.contains(&NOW) && keep.contains(&(NOW - DAY)));
        let of_a_wrong_clock = wrong.iter().filter(|made| keep.contains(made)).count();
        assert!(of_a_wrong_clock <= 2, "{keep:?}");
    }

    #[test]
    fn making_a_copy_lets_go_of_the_old_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        let _db = with_songs(&path, 2);
        for day in 0..30 {
            make(&path, NOW + day * DAY, &[]).unwrap();
        }
        let there = list(&path);
        assert!((4..=6).contains(&there.len()), "{}", there.len());
        assert_eq!(there[0].made_at, NOW + 29 * DAY);
        assert!(there.is_sorted_by(|a, b| a.made_at > b.made_at));
    }

    /// A damaged database: the newest sound copy takes its place, whole. A copy that
    /// is damaged itself, and one of a later version of the app, are passed over.
    #[test]
    fn a_damaged_database_is_replaced_by_the_newest_sound_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        let db = with_songs(&path, 2);
        make(&path, NOW - 3 * DAY, &[]).unwrap();
        db.create_playlist("Drive", 1).unwrap();
        make(&path, NOW - 2 * DAY, &[]).unwrap();
        db.create_playlist("Rain", 1).unwrap();
        let later = make(&path, NOW - DAY, &[]).unwrap();
        let torn = make(&path, NOW, &[]).unwrap();
        db.checkpoint().unwrap();
        drop(db);
        Connection::open(&later.path)
            .unwrap()
            .pragma_update(None, "user_version", 9999)
            .unwrap();
        damage(&torn.path);
        damage(&path);

        let opened = Db::open(&path).unwrap();
        assert_eq!(opened.restored_from, Some(NOW - 2 * DAY));
        let aside = opened.recovered_corrupt_db.unwrap();
        assert_eq!(fs::read(aside).unwrap(), vec![0x5a_u8; 8192]);
        assert_eq!(opened.db.load_tracks().unwrap().len(), 2);
        assert_eq!(opened.db.playlists().unwrap().len(), 1);
        // The copies are all still there, and nothing half made beside them.
        assert_eq!(list(&path).len(), 4);
        drop(opened.db);
        let beside: Vec<String> = names(dir.path())
            .into_iter()
            .filter(|name| !name.contains(".corrupt-"))
            .collect();
        assert_eq!(beside, ["backups", "library.db"]);
        // The next start is one like any other.
        let again = Db::open(&path).unwrap();
        assert!(again.recovered_corrupt_db.is_none() && again.restored_from.is_none());
        assert_eq!(again.db.playlists().unwrap().len(), 1);
    }

    /// No copy that is sound: a new, empty database, as before there were copies.
    #[test]
    fn without_a_sound_copy_the_library_begins_anew() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        drop(with_songs(&path, 2));
        let only = make(&path, NOW, &[]).unwrap();
        damage(&only.path);
        damage(&path);
        let opened = Db::open(&path).unwrap();
        assert!(opened.recovered_corrupt_db.is_some());
        assert!(opened.restored_from.is_none());
        assert!(opened.db.load_tracks().unwrap().is_empty());
    }

    /// Before the first copy was made there may be the one from before an upgrade.
    #[test]
    fn the_copy_from_before_an_upgrade_is_better_than_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        drop(with_songs(&path, 5));
        fs::copy(&path, dir.path().join("library.db.bak-v10")).unwrap();
        damage(&path);
        let opened = Db::open(&path).unwrap();
        assert!(opened.restored_from.is_some());
        assert_eq!(opened.db.load_tracks().unwrap().len(), 5);
    }
}
