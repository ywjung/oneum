//! Music of a network folder kept on the device: an album of a NAS is fetched into a
//! folder of the app's own, which is a music folder of the library like any other. What
//! is there is played without the network.
//!
//! Where a file is kept follows from its address alone ([`Keeper::place`]): nothing is
//! written down about what was fetched, so nothing can be out of step with what is
//! there. A song is on the device when its file is there with the size the server gives.
//!
//! A file is written under another name in a hidden folder and moved to its place when it
//! is whole: the library never sees half a song. A lost connection is taken up where it
//! broke off, a few times; what has come by then stays, and the rest is fetched when the
//! listener asks for the album again.
use crate::audio::remote::{HttpSource, RemoteFile};
use crate::library::{cover_file, cue, fnv1a64};
use crate::net::http::Url;
use crate::net::{NetError, dav, folders, upnp};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use symphonia::core::io::MediaSource;

/// The name of the folder (the listener of an iPhone sees it among the app's files).
pub const FOLDER: &str = "Network Music";
/// What is being fetched lies in here (a scan passes a hidden folder by).
const PARTIAL: &str = ".partial";
/// This much of the device is left free: a full one harms more than this app.
pub const SPARE_BYTES: u64 = 200 << 20;
/// The most files fetched at one asking, folders looked into for it, and how deep.
const MAX_FILES: usize = 20_000;
const MAX_FOLDERS: usize = 5_000;
const MAX_DEPTH: usize = 12;
/// The longest a file without a told length can be.
const MAX_UNTOLD_BYTES: u64 = 8 << 30;
/// Words and sheets are small; what is called one and is not is left where it is.
const MAX_BESIDE_BYTES: u64 = 64 << 20;
/// The longest name (without its ending) a file or folder gets, in bytes: file systems
/// take 255 for all of it.
const MAX_STEM_BYTES: usize = 180;
const PIECE_BYTES: usize = 256 << 10;

/// Folders a NAS keeps for itself inside a share.
const NOT_MUSIC: [&str; 7] = [
    "@eaDir",
    "#recycle",
    "#snapshot",
    "@Recycle",
    "@Recently-Snapshot",
    "$RECYCLE.BIN",
    "System Volume Information",
];

/// A file to be fetched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    pub url: String,
    /// Its size, if the server tells it.
    pub size: Option<u64>,
    /// Where it goes, in the folder music is kept in.
    pub to: PathBuf,
    /// A song (and not a cover, a sheet or words beside one).
    pub song: bool,
}

/// What keeping a folder of the network comes to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    /// What is not on the device yet, folder by folder.
    pub files: Vec<Wanted>,
    /// The songs of the folder and of those in it, and how many are on the device.
    pub songs: usize,
    pub songs_here: usize,
    /// How much is to be fetched, as far as the sizes are told.
    pub bytes: u64,
    /// The server does not tell the size of every file.
    pub unsized_files: bool,
    /// Folders inside that could not be read.
    pub unread: usize,
    /// There is more than is fetched at one asking.
    pub cut: bool,
}

impl Plan {
    /// How many songs are to be fetched.
    pub fn songs_to_come(&self) -> usize {
        self.files.iter().filter(|file| file.song).count()
    }
}

/// How far the fetching is, for whoever watches it; and how to stop it.
#[derive(Debug, Default)]
pub struct Progress {
    pub songs: AtomicUsize,
    pub bytes: AtomicU64,
    stop: AtomicBool,
}

impl Progress {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
}

/// How the fetching ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// All was asked for (see [`Outcome::missed`]).
    Done,
    Stopped,
    /// The device has no more room.
    Full,
    /// The server could not be reached any more.
    Lost,
    /// The device did not take what was written.
    Unwritable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    pub end: End,
    /// Songs that came.
    pub songs: usize,
    /// Songs the server did not hand out.
    pub missed: usize,
}

/// Why one file did not come.
enum Failure {
    End(End),
    /// This one is not to be had; the next may be.
    Missed(io::Error),
}

/// Keeps music of the network in a folder.
#[derive(Clone)]
pub struct Keeper {
    root: PathBuf,
    /// Held while something is put into its place (see [`Keeper::hold`]).
    placing: Arc<Mutex<()>>,
    /// How long is waited before each try to go on after the connection was lost. (A
    /// phone's app that was out of sight finds its connections gone, and the network a
    /// moment later.)
    pub waits: Vec<Duration>,
    /// How much room the device has.
    pub space: fn(&Path) -> Option<u64>,
}

impl Keeper {
    pub fn new(root: &Path) -> Self {
        // (As the library spells it, whether or not it is there yet.)
        let above = root.parent().map(crate::library::resolved);
        let root = match (above, root.file_name()) {
            (Some(Ok(above)), Some(name)) => above.join(name),
            _ => root.to_path_buf(),
        };
        Self {
            root,
            placing: Arc::default(),
            waits: [1, 2, 4, 8, 15].map(Duration::from_secs).to_vec(),
            space: crate::platform::disk::free_bytes,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where the file or folder at an address is kept, whether or not it is there.
    pub fn place(&self, url: &str) -> Option<PathBuf> {
        place_of(url).map(|place| self.root.join(place))
    }

    /// Whether the file at an address is on the device, as large as the server says.
    pub fn holds(&self, url: &str, size: Option<u64>) -> bool {
        self.place(url).is_some_and(|file| is_whole(&file, size))
    }

    /// How much room there is where music is kept, whether or not the folder is there.
    pub fn room(&self) -> Option<u64> {
        let folder = self.root.ancestors().find(|above| above.is_dir())?;
        (self.space)(folder)
    }

    /// While this is held, nothing that is being fetched gets into its place and the
    /// library is told of nothing. Whoever deletes stops the fetching first and holds
    /// this: what is deleted then does not come back.
    pub fn hold(&self) -> MutexGuard<'_, ()> {
        self.placing.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether anything of the folder at an address is on the device.
    pub fn holds_any(&self, url: &str) -> bool {
        self.place(url).is_some_and(|folder| folder.is_dir())
    }

    /// Looks what the folder at `url` holds, with all folders in it, and what of it is
    /// not on the device. `None` when `go_on` said no in between.
    pub fn plan(&self, url: &str, go_on: impl Fn() -> bool) -> Result<Option<Plan>, NetError> {
        let mut plan = Plan::default();
        let mut to_read = vec![(url.to_owned(), 0)];
        let mut read = 0;
        while let Some((folder, depth)) = to_read.pop() {
            if !go_on() {
                return Ok(None);
            }
            if read >= MAX_FOLDERS {
                plan.cut = true;
                break;
            }
            read += 1;
            let credentials = folders::credentials_for(&folder);
            let listing = match dav::listing(&folder, &credentials.access()) {
                Ok(listing) => listing,
                // (A folder inside that is not to be read does not hold up the rest. A
                // server that is not there any more does.)
                Err(NetError::Status(status)) if depth > 0 => {
                    tracing::info!(status, "a folder of the network could not be read");
                    plan.unread += 1;
                    continue;
                }
                Err(error) => return Err(error),
            };
            plan.cut |= listing.cut;
            let (inside, files): (Vec<_>, Vec<_>) =
                listing.entries.into_iter().partition(|entry| entry.folder);
            for file in self.wanted_of(&files, &mut plan) {
                if plan.files.len() >= MAX_FILES {
                    plan.cut = true;
                    break;
                }
                match file.size {
                    Some(size) => plan.bytes += size,
                    None => plan.unsized_files = true,
                }
                plan.files.push(file);
            }
            if depth >= MAX_DEPTH {
                plan.cut |= !inside.is_empty();
                continue;
            }
            // (The last one in is the next one read: in their own order.)
            let inside = inside
                .into_iter()
                .filter(|entry| !NOT_MUSIC.contains(&entry.name.as_str()));
            to_read.extend(inside.rev().map(|entry| (entry.url, depth + 1)));
        }
        Ok(Some(plan))
    }

    /// Of the files of one folder, those that are to be fetched: what belongs to its
    /// songs first, so that a song never comes into the library before its cover.
    fn wanted_of(&self, files: &[dav::Entry], plan: &mut Plan) -> Vec<Wanted> {
        let stem = |name: &str| name.rsplit_once('.').map(|(stem, _)| stem.to_lowercase());
        let is_song = |file: &dav::Entry| upnp::type_of_name(&file.name).is_some();
        let songs: BTreeSet<String> = files
            .iter()
            .filter(|file| is_song(file))
            .filter_map(|file| stem(&file.name))
            .collect();
        let beside = |file: &dav::Entry| {
            let ending = Path::new(&file.name).extension().and_then(|e| e.to_str());
            let ending = ending.unwrap_or_default().to_ascii_lowercase();
            file.size.is_none_or(|size| size <= MAX_BESIDE_BYTES)
                && match ending.as_str() {
                    "cue" => true,
                    "lrc" | "txt" => stem(&file.name).is_some_and(|stem| songs.contains(&stem)),
                    _ => cover_file(Path::new(&file.name)),
                }
        };
        let mut wanted = Vec::new();
        for song in [false, true] {
            for file in files {
                if is_song(file) != song || (!song && !beside(file)) {
                    continue;
                }
                let Some(to) = place_of(&file.url) else {
                    continue;
                };
                let here = is_whole(&self.root.join(&to), file.size);
                if song {
                    plan.songs += 1;
                    plan.songs_here += usize::from(here);
                }
                if !here {
                    wanted.push(Wanted {
                        url: file.url.clone(),
                        size: file.size,
                        to,
                        song,
                    });
                }
            }
        }
        wanted
    }

    /// Removes what an app that was ended left half fetched. (Not while something is
    /// being fetched.)
    pub fn tidy(&self) {
        let partial = self.root.join(PARTIAL);
        if let Err(error) = fs::remove_dir_all(&partial)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "what was half fetched could not be removed");
        }
    }

    /// Fetches what is planned. `came` is told the files that are in their place, a
    /// folder at a time.
    pub fn fetch(
        &self,
        plan: &Plan,
        progress: &Progress,
        mut came: impl FnMut(&[PathBuf]),
    ) -> Outcome {
        let mut outcome = Outcome {
            end: End::Done,
            songs: 0,
            missed: 0,
        };
        let partial = self.root.join(PARTIAL);
        self.tidy();
        if let Err(error) = fs::create_dir_all(&partial) {
            tracing::warn!(%error, "the folder for music of the network cannot be made");
            outcome.end = End::Unwritable;
            return outcome;
        }
        let mut arrived: Vec<PathBuf> = Vec::new();
        let mut tell = |arrived: &mut Vec<PathBuf>| {
            let _held = self.hold();
            // (What was deleted in between has not come.)
            arrived.retain(|file| file.is_file());
            if !arrived.is_empty() {
                came(arrived);
            }
            arrived.clear();
        };
        for file in &plan.files {
            let to = self.root.join(&file.to);
            if arrived
                .last()
                .is_some_and(|last| last.parent() != to.parent())
            {
                tell(&mut arrived);
            }
            if is_whole(&to, file.size) {
                // (It came with another folder that was fetched since this was planned.)
                progress
                    .bytes
                    .fetch_add(file.size.unwrap_or(0), Ordering::Relaxed);
                if file.song {
                    outcome.songs += 1;
                    progress.songs.fetch_add(1, Ordering::Relaxed);
                }
                continue;
            }
            match self.fetch_one(file, &partial.join("file"), &to, progress) {
                Ok(()) => {
                    arrived.push(to);
                    if file.song {
                        outcome.songs += 1;
                        progress.songs.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Err(Failure::Missed(error)) => {
                    // (Told by what went wrong: the address is the listener's own.)
                    tracing::info!(%error, "a file of the network could not be fetched");
                    outcome.missed += usize::from(file.song);
                }
                Err(Failure::End(end)) => {
                    outcome.end = end;
                    break;
                }
            }
        }
        tell(&mut arrived);
        self.tidy();
        outcome
    }

    /// Fetches one file as `part` and moves it to its place.
    fn fetch_one(
        &self,
        file: &Wanted,
        part: &Path,
        to: &Path,
        progress: &Progress,
    ) -> Result<(), Failure> {
        let room = (self.space)(&self.root);
        if room.is_some_and(|room| room < SPARE_BYTES.saturating_add(file.size.unwrap_or(0))) {
            return Err(Failure::End(End::Full));
        }
        let mut out = File::create(part).map_err(|error| disk_failure(&error))?;
        let counted = AtomicU64::new(0);
        let written = self.copy(file, &mut out, progress, &counted);
        let moved = written.and_then(|()| {
            // (On the disk before it has its name: after a sudden end of the power a
            // song that is there is whole.)
            out.sync_all().map_err(|error| disk_failure(&error))?;
            drop(out);
            let _held = self.hold();
            if progress.stopped() {
                return Err(Failure::End(End::Stopped));
            }
            if let Some(folder) = to.parent() {
                fs::create_dir_all(folder).map_err(|error| disk_failure(&error))?;
            }
            fs::rename(part, to).map_err(|error| match disk_failure(&error) {
                Failure::End(End::Full) => Failure::End(End::Full),
                // (In use as it is, or a folder in its place: that one file.)
                _ => Failure::Missed(error),
            })
        });
        if moved.is_err() {
            progress
                .bytes
                .fetch_sub(counted.load(Ordering::Relaxed), Ordering::Relaxed);
        }
        moved
    }

    /// Writes what the address gives into `out`, going on where it was after a lost
    /// connection. `counted` is what of it `progress` has been told.
    fn copy(
        &self,
        file: &Wanted,
        out: &mut File,
        progress: &Progress,
        counted: &AtomicU64,
    ) -> Result<(), Failure> {
        let mut source: Option<HttpSource> = None;
        let mut piece = vec![0u8; PIECE_BYTES];
        // Where it is, the furthest it has been, and the file's length when it was
        // begun.
        let (mut at, mut furthest) = (0u64, 0u64);
        let mut whole: Option<u64> = None;
        let mut tries = 0;
        loop {
            if progress.stopped() {
                return Err(Failure::End(End::Stopped));
            }
            let read = match &mut source {
                Some(source) => source.read(&mut piece),
                none => open_at(&file.url, at, whole).and_then(|opened| {
                    if opened.at != at {
                        // From the start again: the file is given only whole, or it is
                        // another one by now.
                        out.set_len(0)?;
                        out.rewind()?;
                        progress.bytes.fetch_sub(at, Ordering::Relaxed);
                        counted.store(0, Ordering::Relaxed);
                        at = 0;
                    }
                    whole = opened.source.byte_len();
                    none.insert(opened.source).read(&mut piece)
                }),
            };
            let error = match read {
                Ok(0) => {
                    let expected = whole.or(file.size);
                    if expected.is_none_or(|length| at >= length) {
                        return Ok(());
                    }
                    io::Error::new(io::ErrorKind::ConnectionAborted, "it ended too soon")
                }
                Ok(count) => {
                    out.write_all(&piece[..count])
                        .map_err(|error| disk_failure(&error))?;
                    at += count as u64;
                    counted.store(at, Ordering::Relaxed);
                    progress.bytes.fetch_add(count as u64, Ordering::Relaxed);
                    if at > whole.unwrap_or(MAX_UNTOLD_BYTES) {
                        return Err(Failure::Missed(io::Error::other("it does not end")));
                    }
                    if at > furthest {
                        furthest = at;
                        tries = 0;
                    }
                    continue;
                }
                Err(error) => error,
            };
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) {
                return Err(Failure::Missed(error));
            }
            let Some(wait) = self.waits.get(tries) else {
                tracing::info!(%error, "the server of a network folder is not to be reached");
                return Err(Failure::End(End::Lost));
            };
            tries += 1;
            source = None;
            pause(*wait, progress);
        }
    }

    /// Deletes what the app keeps at `place` (a folder with all that is in it) and
    /// returns the files that are gone. Only music, and what is fetched beside it: a
    /// file of the listener's own stays, with its folder.
    pub fn remove(&self, place: &Path) -> Vec<PathBuf> {
        if !self.is_inside(place) {
            return Vec::new();
        }
        let mut gone = Vec::new();
        let mut folders = vec![place.to_path_buf()];
        let mut seen = Vec::new();
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(&folder).into_iter().flatten().flatten() {
                match entry.file_type() {
                    // (A link the listener put there is not gone into.)
                    Ok(kind) if kind.is_dir() => folders.push(entry.path()),
                    Ok(kind)
                        if kind.is_file() && is_ours(&entry.path()) && delete(&entry.path()) =>
                    {
                        gone.push(entry.path());
                    }
                    _ => {}
                }
            }
            seen.push(folder);
        }
        for folder in seen.iter().rev() {
            self.remove_empty(folder);
        }
        self.remove_empty_above(place);
        gone
    }

    /// Deletes these files, as far as they are kept here: songs that have left the
    /// library. What was fetched beside them goes with the last song of a folder and
    /// of those in it (the cover of an album lies above its discs).
    pub fn remove_files(&self, files: &[PathBuf]) {
        let mut folders = BTreeSet::new();
        for file in files {
            if self.is_inside(file) && delete(file) {
                folders.extend(file.parent().map(Path::to_path_buf));
            }
        }
        for folder in folders {
            for folder in folder.ancestors() {
                if self.is_root(folder) || !self.is_inside(folder) || holds_music(folder) {
                    break;
                }
                for file in files_in(folder).iter().filter(|file| is_ours(file)) {
                    delete(file);
                }
                self.remove_empty(folder);
            }
        }
    }

    /// The files that go when these songs have left the library, of those that are kept
    /// here. `left` says of a sheet whether the library still has a song of it.
    pub fn files_of(&self, songs: &[PathBuf], left: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
        let mut files = BTreeSet::new();
        for song in songs {
            match cue::sheet_of(song) {
                None => {
                    files.insert(song.clone());
                }
                Some(sheet) if !left(sheet) => {
                    files.insert(cue::real_file(song).into_owned());
                    files.insert(sheet.to_path_buf());
                }
                Some(_) => {}
            }
        }
        files.retain(|file| self.is_inside(file));
        files.into_iter().collect()
    }

    /// Whether a path is the folder music is kept in, or lies in it. (By where it is on
    /// the disk: the library may spell the folder otherwise.)
    pub fn is_inside(&self, path: &Path) -> bool {
        let Ok(root) = crate::library::resolved(&self.root) else {
            return false;
        };
        if path.components().any(|step| step == Component::ParentDir) {
            return false;
        }
        // (The file may be gone, and its folder: by the nearest one that is there.)
        path.ancestors()
            .find_map(|above| crate::library::resolved(above).ok())
            .is_some_and(|above| above.starts_with(&root))
    }

    /// Whether a folder is the one music is kept in.
    pub fn is_root(&self, folder: &Path) -> bool {
        let root = crate::library::resolved(&self.root).ok();
        root.is_some() && crate::library::resolved(folder).ok() == root
    }

    /// Removes a folder in here that has nothing in it but what a desktop leaves there.
    fn remove_empty(&self, folder: &Path) -> bool {
        if self.is_root(folder) || !self.is_inside(folder) {
            return false;
        }
        if let Ok(mut entries) = fs::read_dir(folder)
            && entries.all(|entry| entry.is_ok_and(|e| e.file_name() == ".DS_Store"))
        {
            let _ = fs::remove_file(folder.join(".DS_Store"));
        }
        fs::remove_dir(folder).is_ok()
    }

    /// Removes the folders above one, as far as they are empty.
    fn remove_empty_above(&self, folder: &Path) {
        for above in folder.ancestors().skip(1) {
            if above.is_dir() && !self.remove_empty(above) {
                break;
            }
        }
    }
}

/// Waits, but not beyond a stop.
fn pause(wait: Duration, progress: &Progress) {
    let step = Duration::from_millis(50);
    let mut left = wait;
    while !left.is_zero() && !progress.stopped() {
        std::thread::sleep(left.min(step));
        left = left.saturating_sub(step);
    }
}

struct Opened {
    source: HttpSource,
    /// Where it stands: where it was asked for, or the start.
    at: u64,
}

/// The file at an address from `at` on; from its start where the server gives it only
/// whole, or where it is not as long as it was (`whole`) any more.
fn open_at(url: &str, at: u64, whole: Option<u64>) -> io::Result<Opened> {
    let mut source = RemoteFile::open(url)?.into_source();
    if at == 0 {
        return Ok(Opened { source, at });
    }
    if source.is_seekable() && source.byte_len() == whole {
        source.seek(SeekFrom::Start(at))?;
        return Ok(Opened { source, at });
    }
    Ok(Opened { source, at: 0 })
}

fn disk_failure(error: &io::Error) -> Failure {
    tracing::warn!(%error, "music of the network could not be written");
    Failure::End(match error.kind() {
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => End::Full,
        _ => End::Unwritable,
    })
}

fn is_whole(file: &Path, size: Option<u64>) -> bool {
    fs::metadata(file).is_ok_and(|meta| meta.is_file() && size.is_none_or(|s| s == meta.len()))
}

fn delete(file: &Path) -> bool {
    match fs::remove_file(file) {
        Ok(()) => true,
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                tracing::warn!(%error, "a file kept from the network could not be deleted");
            }
            false
        }
    }
}

fn is_music(file: &Path) -> bool {
    let name = file.file_name().and_then(|name| name.to_str());
    name.is_some_and(|name| upnp::type_of_name(name).is_some())
}

/// The files directly in a folder.
fn files_in(folder: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    entries
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.path())
        .collect()
}

/// Whether there is a song in a folder or in one of those in it.
pub fn holds_music(folder: &Path) -> bool {
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    entries.into_iter().any(|entry| match entry.file_type() {
        Ok(kind) if kind.is_dir() => holds_music(&entry.path()),
        _ => is_music(&entry.path()),
    })
}

/// Whether a file is of a kind that is fetched.
fn is_ours(file: &Path) -> bool {
    let ending = file.extension().and_then(|e| e.to_str()).unwrap_or("");
    is_music(file)
        || cover_file(file)
        || ["cue", "lrc", "txt"]
            .iter()
            .any(|ours| ending.eq_ignore_ascii_case(ours))
}

/// Where the file or folder at an address goes, below the folder music is kept in: the
/// server's name, then the steps of the address.
fn place_of(url: &str) -> Option<PathBuf> {
    let url = Url::parse_web(url).ok()?;
    let own_port = if url.secure { 443 } else { 80 };
    let server = match url.port {
        port if port == own_port => url.host.clone(),
        port => format!("{}_{port}", url.host),
    };
    // (The colons of an IPv6 address.)
    let mut place = PathBuf::from(file_name(&server.replace(':', "_")));
    let path = url.path.split('?').next().unwrap_or_default();
    for step in path.split('/').filter(|step| !step.is_empty()) {
        place.push(file_name(&dav::decoded(step)));
    }
    Some(place)
}

/// A name of the server's as one every system takes for a file or folder. A name that
/// has to be changed gets a mark of what it was, so that two of them do not become one;
/// the mark leaves out the ending, so that a song and the words beside it still have one
/// name.
fn file_name(name: &str) -> String {
    /// Names Windows takes for devices.
    const DEVICES: [&str; 4] = ["CON", "PRN", "AUX", "NUL"];
    let (stem, ending) = match name.rsplit_once('.') {
        Some((stem, ending))
            if !stem.is_empty()
                && (1..=5).contains(&ending.len())
                && ending.bytes().all(|b| b.is_ascii_alphanumeric()) =>
        {
            (stem, Some(ending))
        }
        _ => (name, None),
    };
    let mut plain: String = stem
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let device = |word: &str| {
        let word = word.to_ascii_uppercase();
        DEVICES.contains(&word.as_str())
            || ["COM", "LPT"].iter().any(|port| {
                word.strip_prefix(port)
                    .is_some_and(|n| n.chars().count() == 1 && n.chars().all(char::is_numeric))
            })
    };
    if plain.is_empty() || plain.starts_with('.') || device(plain.split('.').next().unwrap_or("")) {
        plain.insert(0, '_');
    }
    if plain.len() > MAX_STEM_BYTES {
        let mut end = MAX_STEM_BYTES;
        while !plain.is_char_boundary(end) {
            end -= 1;
        }
        plain.truncate(end);
    }
    // (A dot or a space at the end of a name is dropped by Windows.)
    if ending.is_none() && plain.ends_with(['.', ' ']) {
        plain.push('_');
    }
    if plain != stem {
        plain.push_str(&format!("~{:08x}", fnv1a64(stem.as_bytes()) as u32));
    }
    match ending {
        Some(ending) => format!("{plain}.{ending}"),
        None => plain,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name every system takes stays as it is; the others are changed, each into one
    /// of its own.
    #[test]
    fn names_that_every_system_takes() {
        for name in [
            "01 하나.flac",
            "Vol. 1",
            "가수 - 앨범 (2001)",
            "#1's",
            "a_b~c.mp3",
        ] {
            assert_eq!(file_name(name), name);
        }
        let changed = [
            "AC/DC",
            "AC\\DC",
            "AC:DC",
            "What?.flac",
            "What*.flac",
            "..",
            ".",
            "",
            " ",
            "Vol. ",
            "Etc.",
            ".hidden.flac",
            "nul.flac",
            "COM1",
            "con",
            "com³.wav",
            "a\u{7}b",
            "a\u{0}",
        ];
        let mut names = BTreeSet::new();
        for name in changed {
            let made = file_name(name);
            assert_ne!(made, name);
            assert!(
                !made.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|']),
                "{made}"
            );
            assert!(
                !made.starts_with('.') && !made.ends_with(['.', ' ']),
                "{made}"
            );
            assert!(!made.chars().any(char::is_control));
            assert!(names.insert(made.to_lowercase()), "{made} twice");
        }
        // A long one is cut between letters, and its ending stays.
        let long = format!("{}.flac", "가".repeat(200));
        let made = file_name(&long);
        assert!(made.len() < 220 && made.ends_with(".flac"), "{made}");
        assert_ne!(made, file_name(&format!("{}나.flac", "가".repeat(200))));
        // A song and its words, and a song and its sheet, are still told as such.
        let stem = |name: &str| file_name(name).rsplit_once('.').unwrap().0.to_string();
        assert_eq!(stem("What?.flac"), stem("What?.lrc"));
    }

    /// Where something is kept follows from its address, and stays inside the folder.
    #[test]
    fn a_place_follows_from_the_address() {
        let place = |url: &str| place_of(url).map(|p| p.to_string_lossy().replace('\\', "/"));
        assert_eq!(
            place("http://nas.local/music/%EA%B0%80/01%20a.flac").as_deref(),
            Some("nas.local/music/가/01 a.flac")
        );
        assert_eq!(
            place("https://NAS.local:5006/music/").as_deref(),
            Some("nas.local_5006/music")
        );
        assert_eq!(
            place("http://[fe80::1]:8080/a.mp3").as_deref(),
            Some("fe80__1_8080/a.mp3")
        );
        assert_eq!(place("ftp://nas/a.mp3"), None);
        for url in [
            "http://nas/a/%2e%2e/%2e%2e/%2E%2E/x.flac",
            "http://nas/../../x.flac",
            "http://nas/a%2F..%2F..%2Fx.flac",
            "http://nas/C%3A%5Cx.flac",
        ] {
            let place = place_of(url).unwrap();
            let plain = |step: Component| matches!(step, Component::Normal(_));
            assert!(place.components().all(plain), "{place:?}");
        }
    }
}
