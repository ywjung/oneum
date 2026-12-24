//! Reading small files that are not trusted to be what their name says.
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// Reads `path` whole if it is a regular file of at most `max` bytes. `Ok(None)` when it
/// is there but not that (larger, or a folder, pipe or device: opening a pipe would wait
/// for a writer, so the kind is looked at first); `Err` when it cannot be read, which
/// says nothing about what it holds. The size is checked again while reading, since the
/// file may grow.
pub fn read_bounded(path: &Path, max: u64) -> io::Result<Option<Vec<u8>>> {
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() || meta.len() > max {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    // One more byte than is allowed: its presence says the file is too large.
    File::open(path)?.take(max + 1).read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= max).then_some(bytes))
}

/// Whether two files hold the same bytes (compared by their lengths first).
pub fn same_content(a: &Path, b: &Path) -> io::Result<bool> {
    let (len_a, len_b) = (std::fs::metadata(a)?.len(), std::fs::metadata(b)?.len());
    if len_a != len_b {
        return Ok(false);
    }
    let (mut a, mut b) = (File::open(a)?, File::open(b)?);
    let (mut piece_a, mut piece_b) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        let read = a.read(&mut piece_a)?;
        if read == 0 {
            return Ok(true);
        }
        b.read_exact(&mut piece_b[..read])?;
        if piece_a[..read] != piece_b[..read] {
            return Ok(false);
        }
    }
}

/// A file or a folder as the log names it: not by its path, which tells of the person
/// (the home folder's name) and of their music (artist, album and song in the names of
/// folders and files), but by a short number made from the path, with the file's kind
/// behind it: `<file 3f9a2c.flac>`, `<path 81c0d4>`. The same path gets the same number,
/// so that the lines about one file can be told from those about another. The log is
/// what a person passes on with a report (see `app::logging`).
pub fn for_log(path: &Path) -> ForLog {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut hasher);
    // A kind as files have them: a few letters and digits. Anything else may be part
    // of a name ("Vol. 2 (Live)").
    let kind = path
        .extension()
        .and_then(|kind| kind.to_str())
        .filter(|kind| kind.len() <= 8 && kind.bytes().all(|b| b.is_ascii_alphanumeric()))
        .map(str::to_ascii_lowercase);
    ForLog {
        number: (hasher.finish() & 0xff_ffff) as u32,
        kind,
    }
}

/// See [`for_log`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForLog {
    number: u32,
    kind: Option<String>,
}

impl std::fmt::Display for ForLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.kind {
            Some(kind) => write!(f, "<file {:06x}.{kind}>", self.number),
            None => write!(f, "<path {:06x}>", self.number),
        }
    }
}

/// Brings `from` (a file, or a folder with all that is in it; links are not followed)
/// into the folder `into` under its own name, and says where it is then.
///
/// What is there already is not there twice afterwards. A file of that name with the
/// same bytes is the file: nothing is copied. A folder of that name takes in what it
/// does not have yet, file by file by the same rule. Only a file that is another one
/// under the same name gets a name of its own beside it ("song 2.flac"). So bringing
/// the same thing in again (the same song opened twice from another app, a folder
/// chosen again after three songs were put into it) adds what is new and no more.
///
/// A file inside a folder that cannot be brought in is left out; the rest still comes
/// ([`take_in_telling`] says which).
pub fn take_in(from: &Path, into: &Path) -> io::Result<PathBuf> {
    take_in_telling(from, into, &mut BroughtIn::default())
}

/// What came of bringing files in (see [`take_in_telling`]).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BroughtIn {
    /// The files that are in the folder now: copied, or there already.
    pub files: usize,
    /// The files that could not be brought in, as they are named from the folder that
    /// was asked for ("Album/Disc 2/02 Song.flac").
    pub left_out: Vec<String>,
}

impl BroughtIn {
    /// How many files were asked for.
    pub fn asked(&self) -> usize {
        self.files + self.left_out.len()
    }

    fn add(&mut self, more: BroughtIn) {
        self.files += more.files;
        self.left_out.extend(more.left_out);
    }
}

/// [`take_in`], counting in `told` the files that are in the folder afterwards and
/// naming those that could not be brought in (one that cannot be read: not downloaded
/// from a cloud drive yet, no right to it, a disk that fails). Half an album is told
/// as half an album.
///
/// What copies that were cut off left in the folders that are written to (see
/// [`copy_whole`]) goes first: nothing else ever takes those hidden files away.
pub fn take_in_telling(from: &Path, into: &Path, told: &mut BroughtIn) -> io::Result<PathBuf> {
    let top = from.parent().unwrap_or(Path::new(""));
    bring_in(from, into, top, told, true)
}

/// The files that music brought into the app's folder left out since this was asked
/// last, with how many came (see [`note_brought_in`]).
pub fn brought_in() -> BroughtIn {
    std::mem::take(&mut *BROUGHT_IN.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Records what came of bringing music in, for the screen to tell ([`brought_in`]):
/// the copying is done where the system hands the files over, away from the screen.
pub fn note_brought_in(told: BroughtIn) {
    BROUGHT_IN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .add(told);
}

static BROUGHT_IN: std::sync::Mutex<BroughtIn> = std::sync::Mutex::new(BroughtIn {
    files: 0,
    left_out: Vec::new(),
});

/// `first_into`: nothing was written into `into` by this call yet (a file is the
/// first of its folder, or the one thing that was asked for).
fn bring_in(
    from: &Path,
    into: &Path,
    top: &Path,
    told: &mut BroughtIn,
    first_into: bool,
) -> io::Result<PathBuf> {
    let name = from
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "nothing to name it by"))?;
    std::fs::create_dir_all(into)?;
    let kind = std::fs::symlink_metadata(from)?.file_type();
    let named = into.join(name);
    if kind.is_dir() {
        let to = if named.exists() && !named.is_dir() {
            free_name(into, name, None)?.into_path()
        } else {
            named
        };
        std::fs::create_dir_all(&to)?;
        clear_leftovers(&to);
        for entry in std::fs::read_dir(from)? {
            let path = entry?.path();
            if let Err(error) = bring_in(&path, &to, top, told, false) {
                tracing::warn!("left out {}: {error}", for_log(&path));
                // (A folder that cannot be read is named as one thing; a file that
                // is not downloaded, by its own name and not by its stub's.)
                let mut named = path.strip_prefix(top).unwrap_or(&path).to_path_buf();
                if let Some(real) = path.file_name().and_then(not_downloaded) {
                    named.set_file_name(real);
                }
                told.left_out.push(named.to_string_lossy().into_owned());
            }
        }
        Ok(to)
    } else if kind.is_file() {
        // A stub is no music: copied, it would be a file nobody can play, and the
        // song it stands for would be missing without a word.
        if not_downloaded(name).is_some() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "not downloaded from the cloud drive yet",
            ));
        }
        if first_into {
            clear_leftovers(into);
        }
        let to = match free_name(into, name, Some(from))? {
            Name::Same(there) => there,
            Name::Free(_) => copy_beside(from, into, name)?,
        };
        told.files += 1;
        Ok(to)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "neither a file nor a folder",
        ))
    }
}

/// Copies the file `from` to `to`, which is there whole or not at all: copied under a
/// name the scan does not read and named only when it is whole. What a copy that
/// stopped half-way left (it failed, or the app was ended while it copied) is not a
/// song, and not a name taken either.
pub fn copy_whole(from: &Path, to: &Path) -> io::Result<()> {
    let copying = Copying::begin(&unfinished(to));
    std::fs::copy(from, &copying.part)
        .and_then(|_| std::fs::rename(&copying.part, to))
        .inspect_err(|_| copying.remove_what_it_wrote())
}

/// Copies the file `from` into `folder` as `name`, like [`copy_whole`], or under a
/// name beside it ([`free_name`]) where another file has that one by the time the copy
/// is whole: copying takes a while, and another file of the same name may have been
/// brought in meanwhile. Where that was the same file, it is the one that is there.
fn copy_beside(from: &Path, folder: &Path, name: &std::ffi::OsStr) -> io::Result<PathBuf> {
    let copying = Copying::begin(&unfinished(&folder.join(name)));
    std::fs::copy(from, &copying.part)
        .and_then(|_| {
            let _naming = naming();
            match free_name(folder, name, Some(&copying.part))? {
                Name::Same(there) => {
                    copying.remove_what_it_wrote();
                    Ok(there)
                }
                Name::Free(to) => {
                    std::fs::rename(&copying.part, &to)?;
                    Ok(to)
                }
            }
        })
        .inspect_err(|_| copying.remove_what_it_wrote())
}

/// Held from looking for a free name ([`free_name`]) until the file has it: of two
/// files brought in at the same time, only one is given a name.
pub fn naming() -> std::sync::MutexGuard<'static, ()> {
    static NAMING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    NAMING.lock().unwrap_or_else(|e| e.into_inner())
}

/// The hidden names (see [`unfinished`]) that copies of this process are being
/// written under, each by one copy: a file of such a name that none of them writes was
/// left by a copy that was cut off. By the name alone, whatever the folder: one folder
/// is reached by more than one spelling of its path, and a file that is being written
/// must never be taken for a leftover. (So a leftover stays a little longer while a
/// file of the same name is copied to another folder.)
static COPYING: std::sync::Mutex<std::collections::BTreeSet<std::ffi::OsString>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// A copy that is being written under a hidden name, for as long as this lives.
struct Copying {
    /// Where it is written: a file of this copy alone.
    part: PathBuf,
    name: std::ffi::OsString,
}

impl Copying {
    /// Says that a copy is about to be written to `part`, or, while another copy is
    /// being written under that name, to another hidden name beside it. What an
    /// earlier copy left there goes first: it may be a file that cannot be written
    /// (the copy of a read-only file is read-only), and this copy would fail on it.
    fn begin(part: &Path) -> Self {
        let mut part = part.to_path_buf();
        let mut copying = COPYING.lock().unwrap_or_else(|e| e.into_inner());
        let name = loop {
            let name = part.file_name().unwrap_or_default().to_os_string();
            if copying.insert(name.clone()) {
                break name;
            }
            part = unfinished(&part);
        };
        let _ = std::fs::remove_file(&part);
        Self { part, name }
    }

    /// After a copy that failed, or that is not needed: nothing of it stays.
    fn remove_what_it_wrote(&self) {
        let _ = std::fs::remove_file(&self.part);
    }
}

impl Drop for Copying {
    fn drop(&mut self) {
        COPYING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.name);
    }
}

/// Whether `name` is one a copy is written under (see [`unfinished`]): ".oneum-",
/// sixteen digits of a number in base sixteen, ".part".
fn is_unfinished(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix(".oneum-")?.strip_suffix(".part"))
        .is_some_and(|number| {
            number.len() == 16
                && number
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
}

/// Removes what copies that were cut off left in `folder` itself: the files of the
/// app's own hidden naming that no copy of this process is being written under. A
/// copy cannot begin under a name while it is looked at here, and one that began
/// before is left alone.
fn clear_leftovers(folder: &Path) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !is_unfinished(&name) || !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let copying = COPYING.lock().unwrap_or_else(|e| e.into_inner());
        if !copying.contains(&name) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// `path` as it is spelled below the one of `folders` it lies in (or is): the folder
/// as it is written there, with the rest of the path behind it. `None` if it lies in
/// none of them.
///
/// The paths are compared as the system resolves them (a phone's folders are reached
/// through `/var` and through `/private/var`): a file the system names one way is
/// found in a folder the library names the other way, and comes back under the name
/// the library has for it.
pub fn spelled_within(path: &Path, folders: &[PathBuf]) -> Option<PathBuf> {
    let resolve = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let at = resolve(path);
    folders.iter().find_map(|folder| {
        let rest = at.strip_prefix(resolve(folder)).ok()?;
        Some(if rest.as_os_str().is_empty() {
            folder.clone()
        } else {
            folder.join(rest)
        })
    })
}

/// Where the file that will be `to` is while it is being copied: a hidden name beside
/// it (the scan and the watcher pass those over), made from its own, so that the next
/// copy to the same place takes the place of what an earlier one left. Short whatever
/// the file is called: a name near the longest a volume takes has no room for more.
/// (What is left under such a name is told by its form: see `is_unfinished`.)
fn unfinished(to: &Path) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    to.file_name().hash(&mut hasher);
    to.with_file_name(format!(".oneum-{:016x}.part", hasher.finish()))
}

/// The name of the file that `name` stands for, if `name` is the stub iCloud Drive
/// leaves in a folder for a file it has not downloaded (".02 Song.flac.icloud" for
/// "02 Song.flac").
fn not_downloaded(name: &std::ffi::OsStr) -> Option<String> {
    let name = name.to_str()?;
    let real = name.strip_prefix('.')?.strip_suffix(".icloud")?;
    (!real.is_empty()).then(|| real.to_string())
}

/// Puts what is in `from` (the sample music that comes with the app) into the folder
/// `name` of `music`, and returns that folder. What is there already with the same
/// bytes is left as it is, so that asking twice adds nothing (see [`take_in`]).
pub fn add_samples(from: &Path, music: &Path, name: &str) -> io::Result<PathBuf> {
    let to = music.join(name);
    std::fs::create_dir_all(&to)?;
    let mut added = 0usize;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        match take_in(&entry.path(), &to) {
            Ok(_) => added += 1,
            Err(error) => tracing::warn!("left out {}: {error}", for_log(&entry.path())),
        }
    }
    if added == 0 {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "there is no sample music to add",
        ));
    }
    Ok(to)
}

/// What [`free_name`] found. Which of the two it is, is known when it looks and only
/// then: whoever asked again whether a file is at the path could find another one that
/// was given the free name meanwhile, and take it for the file with the same bytes. (A
/// song was then told as brought in and was nowhere.)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Name {
    /// Nothing had this name. It is only sure to stay free while [`naming`] is held.
    Free(PathBuf),
    /// The file of this name has the same bytes as the one a name was looked for.
    Same(PathBuf),
}

impl Name {
    /// The path, whichever it is.
    pub fn into_path(self) -> PathBuf {
        match self {
            Name::Free(path) | Name::Same(path) => path,
        }
    }
}

/// A path in `folder` for something named `name`: the name itself, or "name 2",
/// "name 3" … (before the extension). With `same_as`, the first of them that is a
/// file with the bytes of that one is the answer, though it is there; otherwise the
/// first that nothing has.
pub fn free_name(
    folder: &Path,
    name: &std::ffi::OsStr,
    same_as: Option<&Path>,
) -> io::Result<Name> {
    let as_path = Path::new(name);
    let stem = as_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let extension = as_path
        .extension()
        .map(|e| e.to_string_lossy().into_owned());
    let numbered = (2..10_000).map(|n| match &extension {
        Some(extension) => folder.join(format!("{stem} {n}.{extension}")),
        None => folder.join(format!("{stem} {n}")),
    });
    for candidate in std::iter::once(folder.join(name)).chain(numbered) {
        if !candidate.exists() {
            return Ok(Name::Free(candidate));
        }
        if let Some(same_as) = same_as
            && candidate.is_file()
            && same_content(same_as, &candidate).unwrap_or(false)
        {
            return Ok(Name::Same(candidate));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "no name is free for it",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_names_a_file_by_a_number_and_its_kind() {
        let song = Path::new("/Users/someone/Music/아이유/Palette/01 팔레트 (feat. G-DRAGON).FLAC");
        let named = for_log(song).to_string();
        assert!(
            named.starts_with("<file ") && named.ends_with(".flac>"),
            "{named}"
        );
        for part in ["someone", "Music", "아이유", "Palette", "팔레트", "/"] {
            assert!(!named.contains(part), "{named} tells {part}");
        }
        // The same file again, and another one.
        assert_eq!(for_log(song).to_string(), named);
        let other = for_log(Path::new(
            "/Users/someone/Music/아이유/Palette/02 이 지금.flac",
        ));
        assert_ne!(other.to_string(), named);
        // What stands behind the last dot of a folder's name is not a kind of file.
        let folder = for_log(Path::new("/Users/someone/Music/Vol. 2 (Live)")).to_string();
        assert!(
            folder.starts_with("<path ") && !folder.contains("Live"),
            "{folder}"
        );
        assert!(for_log(Path::new("/m/a")).to_string().starts_with("<path "));
    }

    /// Brought in again, what is there already stays as it is: the same file is the
    /// same file, a folder takes in only what is new, and only another file of the
    /// same name gets a name of its own.
    /// The sample music is put into a folder of its own in the music folder, as it is
    /// laid out (artist, album, files); asked for again, it is not there twice.
    #[test]
    fn the_sample_music_is_added_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let samples = dir.path().join("samples");
        let album = samples.join("Artist").join("Album");
        std::fs::create_dir_all(&album).expect("mkdir");
        std::fs::write(album.join("01 Song.mp3"), b"one").expect("write");
        std::fs::write(album.join("cover.jpg"), b"picture").expect("write");
        let music = dir.path().join("Documents");
        let to = add_samples(&samples, &music, "Sample Music").expect("added");
        assert_eq!(to, music.join("Sample Music"));
        let song = to.join("Artist").join("Album").join("01 Song.mp3");
        assert_eq!(std::fs::read(&song).expect("read"), b"one");
        assert!(to.join("Artist").join("Album").join("cover.jpg").is_file());
        // Again: nothing more.
        add_samples(&samples, &music, "Sample Music").expect("added again");
        let files: Vec<_> = std::fs::read_dir(to.join("Artist").join("Album"))
            .expect("read_dir")
            .collect();
        assert_eq!(files.len(), 2, "{files:?}");
        // Nothing to add is said so.
        let empty = dir.path().join("empty");
        std::fs::create_dir_all(&empty).expect("mkdir");
        assert!(add_samples(&empty, &music, "Other").is_err());
    }

    #[test]
    fn what_is_brought_in_again_is_not_there_twice() {
        let dir = tempfile::tempdir().unwrap();
        let (outside, inside) = (dir.path().join("outside"), dir.path().join("inside"));
        let album = outside.join("Album");
        std::fs::create_dir_all(album.join("Disc 2")).unwrap();
        std::fs::write(album.join("one.flac"), b"one").unwrap();
        std::fs::write(album.join("Disc 2/two.flac"), b"two").unwrap();
        std::fs::write(outside.join("single.flac"), b"single").unwrap();
        let listed = |folder: &Path| -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(folder)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };

        // A file, twice: one file.
        let first = take_in(&outside.join("single.flac"), &inside).unwrap();
        assert_eq!(first, inside.join("single.flac"));
        assert_eq!(
            take_in(&outside.join("single.flac"), &inside).unwrap(),
            first
        );
        // Another file under the same name: beside it; and that one again: itself.
        std::fs::write(outside.join("single.flac"), b"another take").unwrap();
        let second = take_in(&outside.join("single.flac"), &inside).unwrap();
        assert_eq!(second, inside.join("single 2.flac"));
        assert_eq!(
            take_in(&outside.join("single.flac"), &inside).unwrap(),
            second
        );
        assert_eq!(std::fs::read(&first).unwrap(), b"single");

        // A folder, then again with a song more in it: the one folder, with the song.
        let folder = take_in(&album, &inside).unwrap();
        assert_eq!(folder, inside.join("Album"));
        std::fs::write(album.join("three.flac"), b"three").unwrap();
        assert_eq!(take_in(&album, &inside).unwrap(), folder);
        assert_eq!(listed(&folder), ["Disc 2", "one.flac", "three.flac"]);
        assert_eq!(listed(&folder.join("Disc 2")), ["two.flac"]);
        assert_eq!(
            listed(&inside),
            ["Album", "single 2.flac", "single.flac"],
            "no \"Album 2\""
        );
        assert!(same_content(&album.join("one.flac"), &folder.join("one.flac")).unwrap());
        assert!(!same_content(&first, &second).unwrap());
    }

    /// A copy that was cut off (the app was ended while it copied) leaves nothing that
    /// is a song or that takes the song's name: the file has its name only once it is
    /// whole, and the next copy writes over what the earlier one left.
    #[test]
    fn what_a_copy_that_was_cut_off_left_is_no_song() {
        let dir = tempfile::tempdir().unwrap();
        let (outside, inside) = (dir.path().join("outside"), dir.path().join("inside"));
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&inside).unwrap();
        let song = outside.join("03 노래.flac");
        std::fs::write(&song, b"the whole song").unwrap();
        // What the copy that was cut off left: under a name the scan passes over.
        let part = unfinished(&inside.join("03 노래.flac"));
        assert!(
            part.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with('.'))
        );
        assert_eq!(part.parent(), Some(inside.as_path()));
        std::fs::write(&part, b"the wh").unwrap();

        let to = take_in(&song, &inside).unwrap();
        assert_eq!(to, inside.join("03 노래.flac"), "the name was not taken");
        assert_eq!(std::fs::read(&to).unwrap(), b"the whole song");
        let names: Vec<String> = std::fs::read_dir(&inside)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["03 노래.flac"], "nothing is left beside it");
        // Another file gets another name for its copy.
        assert_ne!(unfinished(&inside.join("04 노래.flac")), part);
    }

    /// What copies that were cut off left in a folder goes when music is brought
    /// into that folder again, whatever is brought: the hidden files of the app's
    /// own naming, there and in the folders below that are written to. Nothing else
    /// goes: not a file that only looks like one, not one in a folder that is not
    /// written to.
    #[test]
    fn what_copies_that_were_cut_off_left_goes_with_the_next_import() {
        let dir = tempfile::tempdir().unwrap();
        let (outside, inside) = (dir.path().join("outside"), dir.path().join("inside"));
        let (album, beside) = (inside.join("Album"), inside.join("Beside"));
        for folder in [&outside.join("Album"), &album, &beside] {
            std::fs::create_dir_all(folder).unwrap();
        }
        std::fs::write(outside.join("song.flac"), b"a song").unwrap();
        std::fs::write(outside.join("Album").join("01.flac"), b"another").unwrap();
        let left = ".oneum-0123456789abcdef.part";
        let kept = [
            ".oneum-0123456789abcdef.part.txt",
            ".oneum-0123456789ABCDE0.part",
            ".oneum-0123.part",
            "x.oneum-0123456789abcdef.part",
            "song.part",
        ];
        for folder in [&inside, &album, &beside] {
            std::fs::write(folder.join(left), b"half").unwrap();
        }
        for name in kept {
            std::fs::write(inside.join(name), b"someone's").unwrap();
        }
        // (A folder of that name is no file of ours.)
        std::fs::create_dir_all(inside.join(".oneum-00000000000000aa.part")).unwrap();

        take_in(&outside.join("song.flac"), &inside).unwrap();
        assert!(
            !inside.join(left).exists(),
            "gone from the folder written to"
        );
        assert!(album.join(left).exists() && beside.join(left).exists());
        for name in kept {
            assert!(inside.join(name).exists(), "{name}");
        }
        assert!(inside.join(".oneum-00000000000000aa.part").is_dir());
        assert_eq!(std::fs::read(inside.join("song.flac")).unwrap(), b"a song");

        // A folder: what it is written into is cleared, the folder beside it is not.
        take_in(&outside.join("Album"), &inside).unwrap();
        assert!(!album.join(left).exists());
        assert!(beside.join(left).exists());
        assert_eq!(std::fs::read(album.join("01.flac")).unwrap(), b"another");
    }

    /// What a copy that was cut off left may be a file that cannot be written (the
    /// copy of a read-only file is read-only): the next copy under that name is made
    /// all the same, at the first try.
    #[test]
    fn a_leftover_that_cannot_be_written_does_not_stop_the_next_copy() {
        let dir = tempfile::tempdir().unwrap();
        let (outside, inside) = (dir.path().join("outside"), dir.path().join("inside"));
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&inside).unwrap();
        // (A name no other test copies under: see `COPYING`.)
        let song = outside.join("a song that was read-only.flac");
        std::fs::write(&song, b"the whole song").unwrap();
        let to = inside.join("a song that was read-only.flac");
        let part = unfinished(&to);
        std::fs::write(&part, b"the wh").unwrap();
        let mut read_only = std::fs::metadata(&part).unwrap().permissions();
        read_only.set_readonly(true);
        std::fs::set_permissions(&part, read_only).unwrap();

        copy_whole(&song, &to).expect("copied at the first try");
        assert_eq!(std::fs::read(&to).unwrap(), b"the whole song");
        assert!(!part.exists());
    }

    /// A copy that is being written by this process is no leftover: bringing other
    /// music into its folder meanwhile leaves its hidden file alone, under whatever
    /// spelling of the folder's path, and a second copy under the same name does not
    /// take the first one's file away as it begins or fails.
    #[test]
    fn a_copy_that_is_being_written_is_not_cleared_away() {
        let dir = tempfile::tempdir().unwrap();
        let inside = dir.path().join("inside");
        std::fs::create_dir_all(&inside).unwrap();
        let part = unfinished(&inside.join("a song being copied.flac"));
        let copying = Copying::begin(&part);
        std::fs::write(&part, b"so far").unwrap();

        clear_leftovers(&inside);
        clear_leftovers(&inside.join("..").join("inside"));
        assert_eq!(std::fs::read(&part).unwrap(), b"so far");
        let second = Copying::begin(&part);
        assert!(
            part.exists(),
            "not taken away by a second copy as it begins"
        );
        second.remove_what_it_wrote();
        assert!(part.exists(), "nor as it fails");
        drop(second);
        clear_leftovers(&inside);
        assert!(part.exists(), "the first is still being written");

        // Once nothing is written under the name, what is there is a leftover.
        drop(copying);
        clear_leftovers(&inside);
        assert!(!part.exists());
        assert!(
            COPYING
                .lock()
                .unwrap()
                .iter()
                .all(|name| Some(name.as_os_str()) != part.file_name())
        );
    }

    /// Different files of one name brought in at the same time ("Open in" for a second
    /// one while the first is still being copied) are all there afterwards, whole and
    /// under names of their own, and the same file twice is there once. (They were
    /// written into one hidden file and given one name: a song was missing, and the
    /// other could hold bytes of both.)
    #[test]
    fn files_of_one_name_brought_in_at_once_are_all_there() {
        const AT_ONCE: usize = 4;
        let dir = tempfile::tempdir().unwrap();
        // (Many rounds: with the free name looked at a second time, one in some hundreds
        // took another song's file for its own.)
        for round in 0..200 {
            let inside = dir.path().join(format!("inside {round}"));
            let ready = std::sync::Barrier::new(AT_ONCE);
            let taken: Vec<(PathBuf, Vec<u8>)> = std::thread::scope(|scope| {
                let threads: Vec<_> = (0..AT_ONCE)
                    .map(|n| {
                        let from = dir.path().join(format!("from {round} {n}"));
                        std::fs::create_dir_all(&from).unwrap();
                        // (The last two bring in the same song, all of one length.)
                        let song = vec![n.min(AT_ONCE - 2) as u8; 100_000];
                        std::fs::write(from.join("01.mp3"), &song).unwrap();
                        let (inside, ready) = (&inside, &ready);
                        scope.spawn(move || {
                            ready.wait();
                            let to = take_in(&from.join("01.mp3"), inside).expect("brought in");
                            (to, song)
                        })
                    })
                    .collect();
                threads.into_iter().map(|t| t.join().unwrap()).collect()
            });
            for (to, song) in &taken {
                assert!(std::fs::read(to).unwrap() == *song, "whole: {to:?}");
            }
            assert_eq!(taken[AT_ONCE - 2].0, taken[AT_ONCE - 1].0, "one song, once");
            let mut names: Vec<String> = std::fs::read_dir(&inside)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            assert_eq!(names, ["01 2.mp3", "01 3.mp3", "01.mp3"]);
        }
    }

    /// A file that is copied whole has its name only when all of it is there, and a
    /// copy that fails leaves nothing: no file of that name, and nothing beside it.
    #[test]
    fn a_copy_is_there_whole_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let (outside, inside) = (dir.path().join("outside"), dir.path().join("inside"));
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&inside).unwrap();
        let names = |folder: &Path| -> Vec<String> {
            std::fs::read_dir(folder)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        };
        let song = outside.join("song.flac");
        std::fs::write(&song, b"the whole song").unwrap();

        let to = inside.join("song.flac");
        copy_whole(&song, &to).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"the whole song");
        assert_eq!(names(&inside), ["song.flac"]);

        // What cannot be copied (it is gone; a folder is no file).
        for from in [outside.join("gone.flac"), outside.clone()] {
            let to = inside.join("other.flac");
            assert!(copy_whole(&from, &to).is_err());
            assert!(!to.exists());
            assert_eq!(names(&inside), ["song.flac"]);
        }
    }

    /// A file that lies in one of the folders is named the way that folder is
    /// written, however the system names it (a phone's folders are reached through
    /// two spellings); one that lies in none of them is in none.
    #[test]
    fn what_lies_in_a_folder_is_named_as_the_folder_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let linked = dir.path().join("Linked");
        let song = linked.join("Album").join("01 노래.flac");
        std::fs::create_dir_all(linked.join("Album")).unwrap();
        std::fs::write(&song, b"x").unwrap();
        let beside = dir.path().join("Linked 2").join("02.flac");
        std::fs::create_dir_all(beside.parent().unwrap()).unwrap();
        std::fs::write(&beside, b"x").unwrap();
        let folders = [dir.path().join("Elsewhere"), linked.clone()];

        // As it is written, and as the system resolves it (on a Mac the temporary
        // folder is reached through `/var` and is `/private/var`).
        let resolved = std::fs::canonicalize(&song).unwrap();
        for spelled in [&song, &resolved] {
            assert_eq!(spelled_within(spelled, &folders), Some(song.clone()));
        }
        // The folder itself is the folder, written as it is (nothing behind it).
        let itself = spelled_within(&std::fs::canonicalize(&linked).unwrap(), &folders);
        assert_eq!(
            itself.as_deref().map(Path::as_os_str),
            Some(linked.as_os_str())
        );
        // A folder beside it whose name begins alike is another folder.
        assert_eq!(spelled_within(&beside, &folders), None);
        assert_eq!(spelled_within(&song, &[]), None);
    }

    /// A folder of which a file cannot be read: the rest comes, and what was left
    /// out is named, with how many came. Asked again when the file can be read, only
    /// that file is added.
    #[cfg(unix)]
    #[test]
    fn what_cannot_be_brought_in_is_named() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (album, inside) = (dir.path().join("out/Album"), dir.path().join("in"));
        std::fs::create_dir_all(album.join("Disc 2")).unwrap();
        std::fs::write(album.join("01 one.flac"), b"one").unwrap();
        std::fs::write(album.join("Disc 2/02 two.flac"), b"two").unwrap();
        let locked = album.join("Disc 2/03 three.flac");
        std::fs::write(&locked, b"three").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&locked).is_ok() {
            eprintln!("note: skipped: this user reads files it has no right to");
            return;
        }

        let mut told = BroughtIn::default();
        let folder = take_in_telling(&album, &inside, &mut told).unwrap();
        assert_eq!(folder, inside.join("Album"));
        assert_eq!(told.files, 2);
        assert_eq!(told.left_out, ["Album/Disc 2/03 three.flac"]);
        assert_eq!(told.asked(), 3);
        assert!(
            !folder.join("Disc 2/03 three.flac").exists(),
            "no empty file"
        );

        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut told = BroughtIn::default();
        take_in_telling(&album, &inside, &mut told).unwrap();
        assert_eq!((told.files, told.left_out.len()), (3, 0));
        assert_eq!(
            std::fs::read(folder.join("Disc 2/03 three.flac")).unwrap(),
            b"three"
        );

        // A file the cloud drive has not downloaded is in the folder as a stub: the
        // stub is not brought in, and the file is named as left out by its own name.
        std::fs::write(album.join("Disc 2/.04 four.flac.icloud"), b"stub").unwrap();
        let mut told = BroughtIn::default();
        take_in_telling(&album, &inside, &mut told).unwrap();
        assert_eq!(told.files, 3);
        assert_eq!(told.left_out, ["Album/Disc 2/04 four.flac"]);
        assert!(!folder.join("Disc 2/.04 four.flac.icloud").exists());
        assert_eq!(not_downloaded(std::ffi::OsStr::new(".icloud")), None);
        assert_eq!(not_downloaded(std::ffi::OsStr::new("song.icloud")), None);

        // What the screen is told adds up over what was brought in, and is told once.
        let _ = brought_in();
        note_brought_in(BroughtIn {
            files: 2,
            left_out: vec!["a.flac".into()],
        });
        note_brought_in(BroughtIn {
            files: 1,
            left_out: vec!["b.flac".into()],
        });
        let all = brought_in();
        assert_eq!((all.files, all.left_out.len(), all.asked()), (3, 2, 5));
        assert_eq!(brought_in(), BroughtIn::default());
    }

    #[test]
    fn only_a_regular_file_within_the_limit_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let small = dir.path().join("small.txt");
        std::fs::write(&small, b"12345").unwrap();
        assert_eq!(read_bounded(&small, 5).unwrap(), Some(b"12345".to_vec()));
        assert_eq!(
            read_bounded(&small, 4).unwrap(),
            None,
            "larger than allowed"
        );
        assert_eq!(read_bounded(dir.path(), 1 << 20).unwrap(), None, "a folder");
        let gone = read_bounded(&dir.path().join("gone"), 10).unwrap_err();
        assert_eq!(gone.kind(), io::ErrorKind::NotFound);
        #[cfg(unix)]
        {
            let pipe = dir.path().join("pipe");
            let made = std::process::Command::new("mkfifo")
                .arg(&pipe)
                .status()
                .is_ok_and(|s| s.success());
            assert!(made);
            assert_eq!(read_bounded(&pipe, 10).unwrap(), None, "not waited for");
        }
    }
}
