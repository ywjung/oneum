//! Generic helpers for small JSON state files (e.g. `settings.json`).
//!
//! Loading never fails: a missing file yields `T::default()`, and so does a file that
//! does not parse, which is renamed aside (`<name>.corrupt`), or one that cannot be
//! read even after a few tries. That one stays where it is and is renamed aside
//! (`<name>.unreadable`) before the first save that would replace it. Either way the
//! user's data is not silently overwritten. Saving is atomic: the content is written to
//! a temporary file in the same directory, synced, and renamed over the destination.
//! A temporary file that a process left when it ended in between goes at a later start.
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Largest state file that is read. The app writes a few kilobytes (at its limits, a
/// few hundred); something far larger under that name is not its file, and is treated
/// like one that does not parse rather than loaded into memory whole.
const MAX_BYTES: u64 = 8 * 1024 * 1024;

/// How often a file that is there but cannot be read is tried, and how long apart: a
/// lock held for a moment by another program (an antivirus or backup scan on Windows)
/// passes.
const READ_ATTEMPTS: u32 = 3;
const READ_RETRY: std::time::Duration = std::time::Duration::from_millis(200);

/// How old a temporary file has to be before it is taken for one that a process ended
/// in the middle of a write left behind: another one may be at its write right now.
const LEFT_BEHIND_AFTER: std::time::Duration = std::time::Duration::from_secs(600);

/// Loads `path` as JSON. Missing or corrupt files yield `T::default()`; so does a file
/// that cannot be read, which is left where it is, and remembered: the first save moves
/// it aside before it puts anything in its place (see [`set_unread_aside`]).
///
/// Read once at the start, so this is also where what an earlier process left half
/// written beside the file goes (see [`clear_left_behind`]).
pub fn load_json<T: DeserializeOwned + Default>(path: &Path) -> T {
    clear_left_behind(path);
    let read = || super::files::read_bounded(path, MAX_BYTES);
    let mut attempt = 1;
    let bytes = loop {
        match read() {
            Ok(bytes) => break bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return T::default(),
            Err(_) if attempt < READ_ATTEMPTS => {
                attempt += 1;
                std::thread::sleep(READ_RETRY);
            }
            Err(err) => {
                // Not moved aside here: that needs only the folder, and would succeed
                // where the file is merely not to be had yet (an iPhone may start the
                // app before it was unlocked for the first time). A run that then
                // ends without saving would have taken the settings from the next.
                let mut unread = unread();
                if !unread.iter().any(|file| file == path) {
                    unread.push(path.to_path_buf());
                }
                tracing::warn!(
                    error = %err,
                    "could not read the settings file; left it in its place and using defaults"
                );
                return T::default();
            }
        }
    };
    // (Read now: whatever was said of it at an earlier try, it is the app's own.)
    unread().retain(|file| file != path);
    let parsed: Result<T, String> = match &bytes {
        Some(bytes) => serde_json::from_slice(bytes).map_err(|err| err.to_string()),
        None => Err(format!(
            "larger than {MAX_BYTES} bytes, or not a regular file"
        )),
    };
    match parsed {
        Ok(value) => value,
        Err(err) => {
            // A file that is what the app wrote but for a member or two (a word that
            // a later version knows, a value of another kind) is read without those:
            // one of them does not cost all the others. What the file held is kept
            // beside it, since the next save writes it without them.
            if let Some((value, left_out)) = bytes.as_deref().and_then(member_by_member::<T>) {
                // (One copy, the latest: the file is read like this at every start
                // until it is next saved.)
                let aside = with_suffix(path, ".partial");
                let copied = fs::copy(path, &aside).is_ok();
                tracing::warn!(
                    error = %err,
                    left_out = ?left_out,
                    copied,
                    "parts of the settings file could not be read; they have their defaults"
                );
                return value;
            }
            let aside = free_aside_name(path, "corrupt");
            match fs::rename(path, &aside) {
                Ok(()) => tracing::warn!(
                    error = %err,
                    "settings file is corrupt; moved it aside and using defaults"
                ),
                Err(rename_err) => tracing::warn!(
                    error = %err,
                    rename_error = %rename_err,
                    "settings file is corrupt and could not be moved aside; using defaults"
                ),
            }
            T::default()
        }
    }
}

/// Reads a JSON object one member at a time: every member that can be read by itself
/// is kept, and one that cannot is left out (it then has the default of `T`). Gives
/// what was read and the names of what was left out; `None` when the bytes are no
/// object, when nothing had to be left out, or when `T` cannot be read from a part
/// of its members at all.
fn member_by_member<T: DeserializeOwned>(bytes: &[u8]) -> Option<(T, Vec<String>)> {
    let serde_json::Value::Object(read) = serde_json::from_slice(bytes).ok()? else {
        return None;
    };
    let mut kept = serde_json::Map::new();
    let mut left_out = Vec::new();
    for (name, member) in read {
        let alone: serde_json::Map<String, serde_json::Value> =
            std::iter::once((name.clone(), member.clone())).collect();
        if serde_json::from_value::<T>(serde_json::Value::Object(alone)).is_ok() {
            kept.insert(name, member);
        } else {
            left_out.push(name);
        }
    }
    if left_out.is_empty() {
        return None;
    }
    let value = serde_json::from_value(serde_json::Value::Object(kept)).ok()?;
    Some((value, left_out))
}

/// Serialises `value` as pretty JSON and atomically replaces `path` with it. It is the
/// newest version there is: a write that was handed over earlier and is still on its
/// way does not replace it afterwards (see [`write_atomic_in_turn`]).
pub fn save_json_atomic<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    write_atomic_in_turn(path, &bytes, take_turn())
}

/// The next place in the order of versions of a state file. Taken at the moment a
/// version is decided on, by whoever will write it (or have it written).
pub(crate) fn take_turn() -> u64 {
    static TURN: AtomicU64 = AtomicU64::new(0);
    TURN.fetch_add(1, Ordering::Relaxed) + 1
}

/// [`write_atomic`] for a file that more than one thread writes: versions reach the
/// file in the order of their turns. One whose turn has been overtaken (a newer
/// version is in the file already) is not written, and that is no error: the file
/// holds what is newer. Without this an older version, handed to a writer thread
/// before a newer one was written elsewhere, could land after it and stay.
pub(crate) fn write_atomic_in_turn(path: &Path, bytes: &[u8], turn: u64) -> io::Result<()> {
    static WRITTEN: std::sync::Mutex<Vec<(PathBuf, u64)>> = std::sync::Mutex::new(Vec::new());
    // Held over the write: the versions of a file follow each other.
    let mut written = WRITTEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let at = written.iter().position(|(file, _)| file == path);
    if at.is_some_and(|at| written[at].1 > turn) {
        return Ok(());
    }
    write_atomic(path, bytes)?;
    match at {
        Some(at) => written[at].1 = turn,
        None => written.push((path.to_path_buf(), turn)),
    }
    Ok(())
}

/// The files [`load_json`] found in their place but could not read (held by another
/// program for longer than its tries take: an antivirus or backup scan on Windows; not
/// to be opened before an iPhone was unlocked): the app runs on the defaults, and what
/// such a file holds is still the listener's.
fn unread() -> std::sync::MutexGuard<'static, Vec<PathBuf>> {
    static UNREAD: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
    UNREAD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Before `path` is replaced: if it is a file that could not be read when it was
/// loaded, what it holds is moved aside now (`<name>.unreadable`). Replacing it would
/// put the defaults the app has run on since over the listener's settings, for good.
/// Where it cannot be moved (another program still holds it), that is the error:
/// nothing is written in its place, and the next save tries again.
fn set_unread_aside(path: &Path) -> io::Result<()> {
    let mut unread = unread();
    let Some(at) = unread.iter().position(|file| file == path) else {
        return Ok(());
    };
    let aside = free_aside_name(path, "unreadable");
    match fs::rename(path, &aside) {
        Ok(()) => tracing::warn!(
            aside = %aside.file_name().unwrap_or_default().to_string_lossy(),
            "the settings file that could not be read at the start is moved aside before it is replaced"
        ),
        // (Gone meanwhile: there is nothing to keep.)
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    unread.swap_remove(at);
    Ok(())
}

/// Writes `bytes` to a temporary sibling of `path`, syncs it and renames it into place.
/// A file in that place that could not be read when it was loaded is moved aside
/// first (see [`set_unread_aside`]).
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    set_unread_aside(path)?;
    let (dir, temp_path) = temp_beside(path)?;
    fs::create_dir_all(&dir)?;
    let file = File::create(&temp_path)?;
    replace_through(file, &temp_path, path, &dir, bytes)
}

/// Writes `bytes` to a file the user named in a save panel. Like [`write_atomic`]
/// where a file can be made beside it, so that what was there is whole until the new
/// one is. Where none can be made, the file itself is written: a sandboxed program is
/// given the one file the user named and nothing else of its folder, a folder may let
/// its files be changed but none added, and a name near the longest a volume takes
/// leaves no room for the temporary one.
pub(crate) fn write_chosen(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let (dir, temp_path) = temp_beside(path)?;
    // (The folder is there: the user chose in it. Where it cannot even be asked
    // about, the file's own error is the one to tell.)
    let _ = fs::create_dir_all(&dir);
    clear_left_behind(path);
    match File::create(&temp_path) {
        Ok(file) => replace_through(file, &temp_path, path, &dir, bytes),
        Err(_) => {
            let mut file = File::create(path)?;
            file.write_all(bytes)?;
            file.sync_all()
        }
    }
}

/// The folder of `path` and the name of a temporary file in it, for [`replace_through`].
fn temp_beside(path: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let file_name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    let mut temp_name = temp_start(file_name);
    temp_name.push(format!(
        "{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let temp_path = dir.join(temp_name);
    Ok((dir, temp_path))
}

/// How the names of all temporary files for `file_name` begin (the process and a count
/// follow).
fn temp_start(file_name: &OsStr) -> OsString {
    let mut start = OsString::from(".");
    start.push(file_name);
    start.push(".tmp-");
    start
}

/// Deletes the temporary files of `path` that a process left when it ended in the
/// middle of a write (a crash, a power cut): each such name is used once, so nothing
/// else would ever take them away.
fn clear_left_behind(path: &Path) {
    let (Some(dir), Some(file_name)) = (path.parent(), path.file_name()) else {
        return;
    };
    let start = temp_start(file_name);
    // (A folder that cannot be listed, as in a sandbox, has none that could be found.)
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let ours = name
            .as_encoded_bytes()
            .strip_prefix(start.as_encoded_bytes())
            .is_some_and(|rest| {
                !rest.is_empty() && rest.iter().all(|b| b.is_ascii_digit() || *b == b'-')
            });
        let old = || {
            let modified = entry.metadata().and_then(|meta| meta.modified());
            modified.is_ok_and(|at| at.elapsed().is_ok_and(|age| age > LEFT_BEHIND_AFTER))
        };
        if ours && old() {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Fills the temporary `file` (at `temp_path`) and puts it in the place of `path`.
fn replace_through(
    mut file: File,
    temp_path: &Path,
    path: &Path,
    dir: &Path,
    bytes: &[u8],
) -> io::Result<()> {
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(temp_path, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp_path);
        return result;
    }
    // Persist the rename itself; failure here is not fatal for the caller.
    if let Ok(dir_handle) = File::open(dir) {
        let _ = dir_handle.sync_all();
    }
    Ok(())
}

/// Where a damaged (or unreadable) file is put aside: `<name>.corrupt`, or if that is
/// taken (by an earlier damaged file, kept for the same reason) `<name>.corrupt-2`,
/// `-3` … The earlier one is never overwritten; after 99 the last name is reused.
fn free_aside_name(path: &Path, why: &str) -> PathBuf {
    let first = with_suffix(path, &format!(".{why}"));
    if !first.exists() {
        return first;
    }
    (2..=99)
        .map(|n| with_suffix(path, &format!(".{why}-{n}")))
        .find(|candidate| !candidate.exists())
        .unwrap_or_else(|| with_suffix(path, &format!(".{why}-99")))
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
    struct Sample {
        volume: f32,
        name: String,
    }

    #[test]
    fn missing_file_yields_default() {
        let dir = tempfile::tempdir().unwrap();
        let loaded: Sample = load_json(&dir.path().join("settings.json"));
        assert_eq!(loaded, Sample::default());
    }

    /// What a process that ended in the middle of a write left beside the file goes at
    /// a later start; what may be another process's write, and every other file, stays.
    #[test]
    fn what_a_write_that_was_cut_off_left_goes_later() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let old = std::time::SystemTime::now() - 2 * LEFT_BEHIND_AFTER;
        let make = |name: &str, old_one: bool| {
            let file = File::create(dir.path().join(name)).unwrap();
            if old_one {
                file.set_modified(old).unwrap();
            }
        };
        make(".settings.json.tmp-1-0", true);
        make(".settings.json.tmp-1-1", false);
        make(".settings.json.tmp-mine", true);
        make(".other.json.tmp-1-0", true);
        make("settings.json.corrupt", true);
        let names = || {
            let files = fs::read_dir(dir.path()).unwrap();
            let mut names: Vec<String> = files
                .map(|file| file.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        let _: Sample = load_json(&path);
        let stay = [
            ".other.json.tmp-1-0",
            ".settings.json.tmp-1-1",
            ".settings.json.tmp-mine",
            "settings.json.corrupt",
        ];
        assert_eq!(names(), stay);
        // The same beside a file the listener has written.
        write_chosen(&dir.path().join("other.json"), b"{}").unwrap();
        assert!(!names().contains(&stay[0].to_string()));
        assert_eq!(names().len(), stay.len(), "that one for the file itself");
    }

    #[test]
    fn a_file_far_larger_than_the_app_writes_is_set_aside_unread() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        // Valid JSON, so that only its size can be the reason.
        let huge = format!(
            r#"{{"volume":0.5,"name":"{}"}}"#,
            "a".repeat(MAX_BYTES as usize)
        );
        fs::write(&path, huge).unwrap();
        assert_eq!(load_json::<Sample>(&path), Sample::default());
        assert!(!path.exists());
        assert!(with_suffix(&path, ".corrupt").exists());
        // Just under the limit is read.
        let large = format!(
            r#"{{"volume":0.5,"name":"{}"}}"#,
            "a".repeat(MAX_BYTES as usize - 100)
        );
        fs::write(&path, large).unwrap();
        assert_eq!(load_json::<Sample>(&path).volume, 0.5);
    }

    #[test]
    fn round_trip_and_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("settings.json");
        let first = Sample {
            volume: 0.5,
            name: "아이유 🎵".into(),
        };
        save_json_atomic(&path, &first).unwrap();
        assert_eq!(load_json::<Sample>(&path), first);

        let second = Sample {
            volume: 1.0,
            name: "b".into(),
        };
        save_json_atomic(&path, &second).unwrap();
        assert_eq!(load_json::<Sample>(&path), second);

        // No temporary files are left behind.
        let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name() != "settings.json")
            .collect();
        assert!(leftovers.is_empty(), "leftover files: {leftovers:?}");
    }

    #[test]
    fn corrupt_file_is_moved_aside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, b"{ not json").unwrap();
        let loaded: Sample = load_json(&path);
        assert_eq!(loaded, Sample::default());
        assert!(!path.exists());
        let aside = dir.path().join("settings.json.corrupt");
        assert_eq!(fs::read(aside).unwrap(), b"{ not json");
    }

    /// A file of which one member cannot be read keeps all its other members; the
    /// one has its default, and the file as it was is kept beside it.
    #[test]
    fn one_member_that_cannot_be_read_does_not_cost_the_others() {
        #[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
        #[serde(default)]
        struct Kinds {
            volume: f32,
            name: String,
            kind: Option<Kind>,
            list: Vec<u32>,
        }
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        enum Kind {
            Old,
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let written = br#"{"volume":0.5,"name":"mine","kind":"Newer","list":[1,2],"later":true}"#;
        fs::write(&path, written).unwrap();
        let loaded: Kinds = load_json(&path);
        assert_eq!(
            loaded,
            Kinds {
                volume: 0.5,
                name: "mine".into(),
                kind: None,
                list: vec![1, 2],
            }
        );
        // The file stays in its place, and what it held is beside it.
        assert_eq!(fs::read(&path).unwrap(), written);
        let aside = dir.path().join("settings.json.partial");
        assert_eq!(fs::read(aside).unwrap(), written);

        // A kind of file that cannot be read from a part of its members (it has no
        // defaults) is moved aside whole, as before.
        fs::write(&path, br#"{"volume":"loud","name":"mine"}"#).unwrap();
        let loaded: Sample = load_json(&path);
        assert_eq!(loaded, Sample::default());
        assert!(!path.exists());
        assert!(dir.path().join("settings.json.corrupt").exists());
    }

    /// A settings file that is there but cannot be read is moved aside before the
    /// defaults (or what was changed since) are saved in its place, so that saving
    /// does not destroy what it holds.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_file_is_moved_aside_not_overwritten() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, br#"{"volume":0.25,"name":"mine"}"#).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&path).is_ok() {
            eprintln!("skipped: permissions do not apply to this user");
            return;
        }
        assert_eq!(load_json::<Sample>(&path), Sample::default());
        save_json_atomic(&path, &Sample::default()).unwrap();
        let aside = with_suffix(&path, ".unreadable");
        fs::set_permissions(&aside, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            fs::read(&aside).unwrap(),
            br#"{"volume":0.25,"name":"mine"}"#
        );
        assert_eq!(load_json::<Sample>(&path), Sample::default());
    }

    /// A run that could not read the settings and ends without saving any (an iPhone
    /// starts the app before it was unlocked for the first time, when no file of it
    /// can be opened) leaves the file where it is: the next start reads it, and from
    /// then on it is saved over like any other.
    #[cfg(unix)]
    #[test]
    fn a_run_that_could_not_read_the_settings_and_saves_none_changes_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mine = br#"{"volume":0.25,"name":"mine"}"#;
        fs::write(&path, mine).unwrap();
        let allow = |mode: u32| {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        };
        allow(0o000);
        if fs::read(&path).is_ok() {
            eprintln!("skipped: permissions do not apply to this user");
            return;
        }
        assert_eq!(load_json::<Sample>(&path), Sample::default());
        allow(0o600);
        assert_eq!(fs::read(&path).unwrap(), mine);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

        let read: Sample = load_json(&path);
        assert_eq!((read.volume, read.name.as_str()), (0.25, "mine"));
        save_json_atomic(&path, &Sample::default()).unwrap();
        assert_eq!(load_json::<Sample>(&path), Sample::default());
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            1,
            "a file that was read is not set aside"
        );
    }

    /// Only what could not be read is set aside: a file that could not be read twice
    /// in a row is moved once, and not what was saved in its place after it.
    #[cfg(unix)]
    #[test]
    fn what_was_saved_after_an_unreadable_file_is_not_set_aside() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, br#"{"volume":0.25,"name":"mine"}"#).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&path).is_ok() {
            eprintln!("skipped: permissions do not apply to this user");
            return;
        }
        assert_eq!(load_json::<Sample>(&path), Sample::default());
        assert_eq!(load_json::<Sample>(&path), Sample::default());
        save_json_atomic(&path, &Sample::default()).unwrap();
        save_json_atomic(&path, &Sample::default()).unwrap();
        assert!(with_suffix(&path, ".unreadable").exists());
        assert!(!with_suffix(&path, ".unreadable-2").exists());
    }

    /// A settings file that could not be read at the start and cannot be moved aside
    /// either (another program holds it for longer than the tries take) is not
    /// written over by the first save once that program has let go: what it holds is
    /// moved aside first. While it cannot be, nothing is saved in its place.
    #[cfg(unix)]
    #[test]
    fn a_file_that_could_be_neither_read_nor_moved_aside_is_not_written_over() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("config");
        fs::create_dir(&folder).unwrap();
        let path = folder.join("settings.json");
        let mine = br#"{"volume":0.25,"name":"mine"}"#;
        fs::write(&path, mine).unwrap();
        let allow = |path: &Path, mode: u32| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        // Not to be read, and in a folder where nothing can be renamed.
        allow(&path, 0o000);
        allow(&folder, 0o555);
        if fs::read(&path).is_ok() {
            allow(&folder, 0o755);
            eprintln!("skipped: permissions do not apply to this user");
            return;
        }
        assert_eq!(load_json::<Sample>(&path), Sample::default());
        assert!(path.exists(), "it stays in its place");
        let held = save_json_atomic(&path, &Sample::default());
        // The other program lets go of it.
        allow(&folder, 0o755);
        assert!(
            held.is_err(),
            "nothing is saved while it cannot be set aside"
        );
        let new = Sample {
            volume: 0.5,
            name: "new".into(),
        };
        save_json_atomic(&path, &new).unwrap();
        let aside = with_suffix(&path, ".unreadable");
        assert!(aside.exists(), "what the file held is kept beside it");
        allow(&aside, 0o600);
        assert_eq!(fs::read(&aside).unwrap(), mine);
        assert_eq!(load_json::<Sample>(&path), new);
        // From then on the file is the app's own again: saved over as always.
        save_json_atomic(&path, &Sample::default()).unwrap();
        assert_eq!(load_json::<Sample>(&path), Sample::default());
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 2);
    }

    /// A file damaged a second time does not take the place of the first one put aside.
    #[test]
    fn an_earlier_damaged_file_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, b"{ first").unwrap();
        assert_eq!(load_json::<Sample>(&path), Sample::default());
        fs::write(&path, b"{ second").unwrap();
        assert_eq!(load_json::<Sample>(&path), Sample::default());
        fs::write(&path, b"{ third").unwrap();
        assert_eq!(load_json::<Sample>(&path), Sample::default());
        let read = |suffix: &str| fs::read(with_suffix(&path, suffix)).unwrap();
        assert_eq!(read(".corrupt"), b"{ first");
        assert_eq!(read(".corrupt-2"), b"{ second");
        assert_eq!(read(".corrupt-3"), b"{ third");
    }

    /// A file the user named where no other file can be made (what a sandboxed program
    /// has of a folder: the one file the save panel gave it) is written itself; where a
    /// file can be made beside it, it is replaced whole and nothing is left beside it.
    #[cfg(unix)]
    #[test]
    fn a_chosen_file_is_written_where_nothing_can_be_made_beside_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Desktop");
        fs::create_dir(&folder).unwrap();
        let path = folder.join("list.m3u8");
        fs::write(&path, b"what was there, and longer than what comes").unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).unwrap();
        let outcome = (
            write_atomic(&path, b"new").map_err(|err| err.kind()),
            write_chosen(&path, b"new"),
        );
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        // (Someone who may do anything, as in a container, can make the file anyway.)
        if outcome.0.is_ok() {
            return;
        }
        assert_eq!(outcome.0, Err(io::ErrorKind::PermissionDenied));
        outcome.1.unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");

        write_chosen(&path, b"newer").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"newer");
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
        // A file that is not there yet, in a folder where files can be made.
        let fresh = folder.join("other.m3u8");
        write_chosen(&fresh, b"first").unwrap();
        assert_eq!(fs::read(&fresh).unwrap(), b"first");
    }

    /// Versions of a file reach it in the order of their turns: one that was decided
    /// on earlier and arrives later (a writer thread that was slow) does not replace
    /// the newer one. Each file has its own order.
    #[test]
    fn an_older_version_does_not_replace_a_newer_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let other = dir.path().join("other.json");
        let earlier = take_turn();
        let later = take_turn();
        assert!(later > earlier);
        write_atomic_in_turn(&path, b"newer", later).unwrap();
        write_atomic_in_turn(&path, b"older", earlier).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"newer");
        // Another file is not held back by that.
        write_atomic_in_turn(&other, b"its own", earlier).unwrap();
        assert_eq!(fs::read(&other).unwrap(), b"its own");
        // The newest of all is written.
        save_json_atomic(
            &path,
            &Sample {
                volume: 0.5,
                name: "x".into(),
            },
        )
        .unwrap();
        assert_eq!(
            load_json::<Sample>(&path),
            Sample {
                volume: 0.5,
                name: "x".into()
            }
        );
        // A write that failed leaves the order as it was: the same turn can be tried
        // again.
        let nowhere = dir.path().join("missing").join("deeper");
        fs::write(
            dir.path().join("missing"),
            b"a file where a folder is needed",
        )
        .unwrap();
        let turn = take_turn();
        assert!(write_atomic_in_turn(&nowhere, b"x", turn).is_err());
        assert!(write_atomic_in_turn(&nowhere, b"x", turn).is_err());
    }
}
