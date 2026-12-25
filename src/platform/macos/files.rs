//! Choosing files on a Mac, and keeping the right to read what was chosen.
//!
//! The app that is downloaded reads every folder with the user's own rights. The app of
//! the Mac App Store runs in the App Sandbox: it reads only its own container and what
//! the user handed it (in the open panel, by dropping it on the window, by opening it
//! from Finder), and that only until the app quits. A bookmark made while the right is
//! there brings it back on later runs. The bookmarks are kept in the app's data folder.
//!
//! Outside the sandbox none of this is done: nothing is kept, nothing has to be reached.
use crate::platform::apple::links::still_to_reach;
use crate::platform::{PickKind, PickRequest};
use objc2::rc::Retained;
use objc2_foundation::{
    NSData, NSString, NSURL, NSURLBookmarkCreationOptions, NSURLBookmarkResolutionOptions,
};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

pub use crate::platform::dialogs::{
    add_sample_music, ask_all_files_access, ask_storage_access, hand_out, has_all_files_access,
    has_storage_access, offers_all_files_access, sample_music,
};

/// Whether the app runs in the App Sandbox (the system sets this for a sandboxed
/// process, and nothing sets it for another).
pub fn in_sandbox() -> bool {
    static IN_SANDBOX: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *IN_SANDBOX.get_or_init(|| std::env::var_os("APP_SANDBOX_CONTAINER_ID").is_some())
}

/// Shows the dialog `request` describes and hands what was chosen to `done` (see
/// `platform::dialogs::pick`). A folder that was chosen is kept (see [`keep_access`]).
pub fn pick(request: PickRequest, done: impl FnOnce(Vec<PathBuf>) + Send + 'static) {
    let keeps = matches!(request.kind, PickKind::Folder | PickKind::FolderInPlace);
    crate::platform::dialogs::pick(request, move |paths| {
        if keeps {
            keep_access(&paths);
        }
        done(paths);
    });
}

/// A folder or a file outside the container that the user handed to the app: where it
/// was then, and the bookmark (as hexadecimal digits) that gives the right to read it.
#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct Link {
    path: String,
    bookmark: String,
    /// A single file (a song that was opened), not a folder.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    file: bool,
}

/// How many single files are kept at most: the oldest are let go. (Each link that is
/// reached holds something of the system's for as long as the app runs.)
const MOST_FILES: usize = 1000;

/// The app's data folder, told once at start-up (see [`restore_linked_folders`]).
static DATA_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// What was handed over in this run and could not be kept for later runs.
static NOT_KEPT: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// How many single files were let go for newer ones since this was last asked (see
/// [`MOST_FILES`]): from the next start on they cannot be read.
static LET_GO: AtomicUsize = AtomicUsize::new(0);

/// The links reached in this run: as they are spelled in the links file, and the URL
/// whose right to read is given back when the link is forgotten.
/// (With the URL the right was asked for with, given back when the link is
/// forgotten; `None` where the system did not give it: nothing to give back.)
static REACHED: Mutex<Vec<(String, Option<Retained<NSURL>>)>> = Mutex::new(Vec::new());

/// The links whose bookmark was made in this run, as they are spelled in the links
/// file: the right they keep is there now (it is what the bookmark was made from).
static MADE: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Held while the list of links is read, changed and written again: that is done from
/// the window's thread (something is handed over) and from the threads that add and
/// remove folders, and a change made between another's reading and writing would be
/// lost. Nothing is looked up on a disk while it is held that can be looked up
/// before or after (a drive that is slow to answer would hold the window's thread
/// behind the thread that waits for it).
static CHANGING: Mutex<()> = Mutex::new(());

/// Locks a mutex whether or not a thread panicked while holding it: what these hold
/// stays usable.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn links_file() -> Option<PathBuf> {
    Some(DATA_DIR.get()?.join("linked-folders.json"))
}

fn load_links() -> Vec<Link> {
    links_file()
        .and_then(|file| std::fs::read(file).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Writes the list of links. An error says the links are not kept for later runs.
fn save_links(links: &[Link]) -> std::io::Result<()> {
    let Some(file) = links_file() else {
        return Err(std::io::Error::other("the app's data folder is not known"));
    };
    let written = serde_json::to_vec_pretty(links)
        .map_err(std::io::Error::other)
        .and_then(|bytes| {
            if let Some(folder) = file.parent() {
                std::fs::create_dir_all(folder)?;
            }
            // Whole or not at all: a half-written list would lose every link.
            let scratch = file.with_extension("json.new");
            std::fs::write(&scratch, bytes)?;
            std::fs::rename(&scratch, &file)
        });
    if let Err(error) = &written {
        tracing::warn!("cannot keep the links to folders: {error}");
    }
    written
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect()
}

/// A path as the system resolves it (as it is, where it cannot be resolved).
fn resolved(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Whether the link's place is `path`, which resolves to `path_resolved` (see
/// [`is_same`]).
fn is_at(link: &Link, path: &Path, path_resolved: &Path) -> bool {
    is_same(Path::new(&link.path), path, path_resolved)
}

/// Whether the right a link keeps is there in this run, and will be on the next: the
/// link was reached with the right given, or its bookmark was made in this run. A link
/// that could not be reached (its bookmark no longer leads anywhere, or its drive is
/// away) keeps nothing that could stand for what is handed over now.
fn lives(link: &Link) -> bool {
    let reached = lock(&REACHED)
        .iter()
        .any(|(path, url)| *path == link.path && url.is_some());
    reached || lock(&MADE).contains(&link.path)
}

/// Whether the right to read `path`, which resolves to `at`, is kept already: by a
/// link to that very file, or by a link to a folder it lies in. Only a link that
/// `lives` counts: beside one that does not, what is handed over now is all the right
/// there is, and it is kept anew (choosing a folder again is how its link is mended).
fn covered(links: &[Link], lives: impl Fn(&Link) -> bool, path: &Path, at: &Path) -> bool {
    links.iter().any(|link| {
        let stands = if link.file {
            is_at(link, path, at)
        } else {
            lies_in(path, at, Path::new(&link.path))
        };
        stands && lives(link)
    })
}

/// Whether `inner` lies in `folder` (or is it), as spelled or as `inner` resolves.
fn lies_in(inner: &Path, inner_resolved: &Path, folder: &Path) -> bool {
    inner.starts_with(folder) || inner_resolved.starts_with(folder)
}

/// Whether `path` lies in `folder` (or is it), both as the system resolves them.
fn is_inside(path: &Path, folder: &Path) -> bool {
    resolved(path).starts_with(resolved(folder))
}

/// A bookmark that carries the right to read `path`, which the app may read just now.
fn bookmark_of(path: &Path) -> Option<String> {
    let url = NSURL::fileURLWithPath(&NSString::from_str(path.to_str()?));
    let made = url.bookmarkDataWithOptions_includingResourceValuesForKeys_relativeToURL_error(
        NSURLBookmarkCreationOptions::WithSecurityScope
            | NSURLBookmarkCreationOptions::SecurityScopeAllowOnlyReadAccess,
        None,
        None,
    );
    match made {
        Ok(data) => Some(to_hex(&data.to_vec())),
        Err(error) => {
            tracing::warn!(
                "cannot keep the right to read {}: {error}",
                crate::storage::files::for_log(path)
            );
            None
        }
    }
}

/// Puts `path` into `links` with a bookmark made now. Says whether one could be made.
/// Of single files only the newest [`MOST_FILES`] stay.
fn put_link(links: &mut Vec<Link>, path: &Path) -> bool {
    let Some(bookmark) = bookmark_of(path) else {
        return false;
    };
    let link = Link {
        path: path.to_string_lossy().into_owned(),
        bookmark,
        file: !path.is_dir(),
    };
    note_made(&link.path);
    LET_GO.fetch_add(place_link(links, link, &resolved(path)), Ordering::Relaxed);
    true
}

/// A bookmark was made in this run for the link spelled `path` (see [`MADE`]).
fn note_made(path: &str) {
    let mut made = lock(&MADE);
    if !made.iter().any(|earlier| earlier == path) {
        made.push(path.to_string());
    }
}

/// The list's part of [`put_link`]: `link`, whose place resolves to `at`, goes into
/// `links` in the place of an earlier link to the same place. The links to what lies
/// in a folder stay as they are: whether the folder's own link stays is not known yet
/// (see [`drop_links_inside`]). Says how many single files were let go for it.
fn place_link(links: &mut Vec<Link>, link: Link, at: &Path) -> usize {
    let path = PathBuf::from(&link.path);
    links.retain(|earlier| !is_at(earlier, &path, at));
    links.push(link);
    let files = links.iter().filter(|link| link.file).count();
    let let_go = files.saturating_sub(MOST_FILES);
    let mut over = let_go;
    links.retain(|link| {
        let goes = link.file && over > 0;
        over -= usize::from(goes);
        !goes
    });
    let_go
}

/// The list's part of [`forget_linked_folder`]: the links to `folder`, which resolves
/// to `at`, go out of `links`. Says whether there was one.
fn drop_links_at(links: &mut Vec<Link>, folder: &Path, at: &Path) -> bool {
    let before = links.len();
    links.retain(|link| !is_same(Path::new(&link.path), folder, at));
    links.len() != before
}

/// The list's part of [`folder_added`]: `folder`, which resolves to `at`, is one of
/// the library's from here on. A folder that has no link of its own gets one, with
/// the bookmark `bookmark` makes now (`None`: none can be made): the right to read
/// it may have come by a link to a folder it lies in, which is forgotten when that
/// folder is chosen and not taken, and the library's folder would be left without.
/// Then the links to what lies in it go (see [`drop_links_inside`]). Says whether
/// the list changed.
fn take_folder(
    links: &mut Vec<Link>,
    folder: &Path,
    at: &Path,
    bookmark: impl FnOnce() -> Option<String>,
) -> bool {
    let mut changed = false;
    if !has_own_link(links, folder, at)
        && let Some(bookmark) = bookmark()
    {
        let link = Link {
            path: folder.to_string_lossy().into_owned(),
            bookmark,
            file: false,
        };
        place_link(links, link, at);
        changed = true;
    }
    drop_links_inside(links, folder, at) || changed
}

/// Whether a link to `folder` itself, which resolves to `at`, is in `links`.
fn has_own_link(links: &[Link], folder: &Path, at: &Path) -> bool {
    links
        .iter()
        .any(|link| !link.file && is_same(Path::new(&link.path), folder, at))
}

/// The links to what lies in `folder`, which resolves to `at`, go out of `links`,
/// where the folder's own link is there to stand for them. Says whether there were
/// any.
fn drop_links_inside(links: &mut Vec<Link>, folder: &Path, at: &Path) -> bool {
    if !has_own_link(links, folder, at) {
        return false;
    }
    let before = links.len();
    links.retain(|link| {
        let there = Path::new(&link.path);
        !(there.starts_with(folder) || there.starts_with(at)) || is_same(there, folder, at)
    });
    links.len() != before
}

/// Whether `path` is `folder`, which resolves to `at`: spelled alike or, for what
/// bears the same name, alike once resolved.
fn is_same(path: &Path, folder: &Path, at: &Path) -> bool {
    is_same_by(path, folder, at, resolved)
}

/// [`is_same`], with `resolve` asking the system where a path leads. The links are
/// many (a thousand songs that were opened one by one, some on drives that answer
/// slowly or not at all), and this is asked of each of them while the list is held:
/// the system is only asked where the name already fits.
fn is_same_by(
    path: &Path,
    folder: &Path,
    at: &Path,
    resolve: impl FnOnce(&Path) -> PathBuf,
) -> bool {
    if path == folder || path == at {
        return true;
    }
    let name = path.file_name();
    (name == folder.file_name() || name == at.file_name()) && resolve(path) == at
}

/// Whether `path` lies in the app's own container (its home, in the sandbox), where
/// it reads without having been handed anything.
fn in_own_container(path: &Path) -> bool {
    std::env::var_os("HOME").is_some_and(|home| is_inside(path, Path::new(&home)))
}

/// Keeps the right to read what the user just handed to the app (chosen in the open
/// panel, dropped on the window, opened from Finder) for later runs. Nothing to do
/// outside the sandbox, for what lies in the app's own container, and for what a link
/// that lives stands for already (see [`covered`]). What cannot be kept is read in
/// this run only (see [`links_not_kept`]).
pub fn keep_access(paths: &[PathBuf]) {
    if !in_sandbox() || paths.is_empty() {
        return;
    }
    // (Where each lies is asked of the system before the list is held.)
    let outside: Vec<(&PathBuf, PathBuf)> = paths
        .iter()
        .filter(|path| !in_own_container(path))
        .map(|path| (path, resolved(path)))
        .collect();
    if outside.is_empty() {
        return;
    }
    let _one = lock(&CHANGING);
    let mut links = load_links();
    let mut changed = false;
    for (path, at) in &outside {
        let path = *path;
        if covered(&links, lives, path, at) {
            continue;
        }
        if put_link(&mut links, path) {
            changed = true;
            lock(&NOT_KEPT).retain(|earlier| earlier != path);
        } else {
            let mut not_kept = lock(&NOT_KEPT);
            if !not_kept.contains(path) {
                not_kept.push(path.clone());
            }
        }
    }
    if changed && save_links(&links).is_err() {
        let mut not_kept = lock(&NOT_KEPT);
        for path in paths {
            if !not_kept.contains(path) {
                not_kept.push(path.clone());
            }
        }
    }
}

/// How many folders and files are read in this run only (see [`NOT_KEPT`]).
pub fn links_not_kept() -> usize {
    lock(&NOT_KEPT).len()
}

/// How many single files can be read until the app is closed and not after that, since
/// newer ones took their places (see [`MOST_FILES`]). Asked once: the count starts
/// again.
pub fn files_let_go() -> usize {
    LET_GO.swap(0, Ordering::Relaxed)
}

/// Tries again to keep what is read in this run only. Says whether all of it is kept
/// now.
pub fn keep_links_again() -> bool {
    let paths: Vec<PathBuf> = std::mem::take(&mut *lock(&NOT_KEPT));
    keep_access(&paths);
    links_not_kept() == 0
}

/// How a link is looked for again. This is asked on the window's thread, at start-up
/// (before there is a window) and whenever the folders are looked at again, once for
/// every link. Left to itself the system would try to mount the volume a link lies on
/// (a share of a server that is switched off: it waits for the network to give up) and
/// may put a window of its own on the screen. A volume that is not there is a folder
/// that cannot be reached, as it is for the app outside the sandbox: it is reached the
/// next time the folders are looked at after it was mounted.
fn reach_options() -> NSURLBookmarkResolutionOptions {
    NSURLBookmarkResolutionOptions::WithSecurityScope
        | NSURLBookmarkResolutionOptions::WithoutUI
        | NSURLBookmarkResolutionOptions::WithoutMounting
}

/// What the system said of a link that it found (see [`reach`]).
struct Answer {
    /// Where what it leads to is now.
    now: PathBuf,
    /// A fresh bookmark, if the one the link has has aged.
    fresh: Option<String>,
    /// Whether it may be read there.
    given: bool,
}

impl Answer {
    /// Where what the link of `was` leads to is to be taken to be: at another place
    /// only with the right to read it there. (Without it the library cannot follow the
    /// folder. Kept under its new place all the same, the link would not tell of the
    /// move again once the right is given, and the folder stayed out of reach.)
    fn place(&self, was: &Path) -> Option<PathBuf> {
        (self.given || self.now == was).then(|| self.now.clone())
    }
}

/// Asks the system for the right to read a link again. `None` while it cannot be
/// reached (a drive that is not plugged in, a share that is not mounted, a folder that
/// was deleted or put into the trash).
fn reach(link: &Link) -> Option<Answer> {
    let bytes = from_hex(&link.bookmark)?;
    let data = NSData::with_bytes(&bytes);
    let mut stale = objc2::runtime::Bool::NO;
    // SAFETY: `stale` is a valid place for the answer for the length of the call.
    let resolved = unsafe {
        NSURL::URLByResolvingBookmarkData_options_relativeToURL_bookmarkDataIsStale_error(
            &data,
            reach_options(),
            None,
            &mut stale,
        )
    };
    let url = match resolved {
        Ok(url) => url,
        Err(error) => {
            tracing::warn!(
                "{} cannot be reached: {error}",
                crate::storage::files::for_log(Path::new(&link.path))
            );
            return None;
        }
    };
    let now = PathBuf::from(url.path()?.to_string());
    if crate::platform::moved_to_trash(Path::new(&link.path), &now) {
        // Not there any more, as after a deletion; put back, it is reached again.
        tracing::info!(
            "{} is in the trash",
            crate::storage::files::for_log(Path::new(&link.path))
        );
        return None;
    }
    // SAFETY: a plain call; the right is kept until the link is forgotten or the app
    // quits (and given back only where it was given: stopping what was not started
    // is not allowed).
    let given = unsafe { url.startAccessingSecurityScopedResource() };
    if !given {
        tracing::warn!(
            "the system did not let {} be read",
            crate::storage::files::for_log(Path::new(&link.path))
        );
    }
    // A bookmark that has aged is made anew while the place can be reached.
    let fresh = stale.as_bool().then(|| bookmark_of(&now)).flatten();
    let mut reached = lock(&REACHED);
    // (What stood for this link without the right, from a try before this one, goes.)
    reached.retain(|(path, url)| url.is_some() || *path != link.path);
    reached.push((link.path.clone(), given.then_some(url)));
    Some(Answer { now, fresh, given })
}

/// Brings back the right to read what was handed to the app on earlier runs. Called
/// once, before the library looks into its folders; `data_dir` is the app's data
/// folder, where the links are kept. Says for each folder where it was and where it is
/// now (`None`: it cannot be reached, as a drive that is not plugged in). Nothing
/// outside the sandbox.
pub fn restore_linked_folders(data_dir: &Path) -> Vec<(PathBuf, Option<PathBuf>)> {
    let _ = DATA_DIR.set(data_dir.to_path_buf());
    if !in_sandbox() {
        return Vec::new();
    }
    let links = load_links();
    tracing::info!(links = links.len(), "running in the App Sandbox");
    reach_and_keep(links)
}

/// Reaches `links` (each is one of the list) and keeps in the list what the system
/// said of them: a fresh bookmark for one that has aged, the new place of what was
/// moved. Says for each folder where it was and where it is now, as
/// [`restore_linked_folders`] does.
fn reach_and_keep(links: Vec<Link>) -> Vec<(PathBuf, Option<PathBuf>)> {
    // (Asked of the system before the list is held: see `CHANGING`.)
    let answers: Vec<_> = links
        .into_iter()
        .map(|link| {
            let answer = reach(&link);
            (link, answer)
        })
        .collect();
    let _one = lock(&CHANGING);
    let mut links = load_links();
    let mut changed = false;
    let mut found = Vec::new();
    for (link, answer) in answers {
        let was = PathBuf::from(&link.path);
        let now = answer.and_then(|answer| {
            let now = answer.place(&was);
            // What was moved is kept under its new place (the library follows a
            // folder).
            let spelled = match &now {
                Some(now) if *now != was => now.to_string_lossy().into_owned(),
                _ => link.path.clone(),
            };
            changed |= note_place(&mut links, &link, &spelled, answer.fresh);
            for reached in lock(&REACHED).iter_mut() {
                if reached.0 == link.path {
                    reached.0.clone_from(&spelled);
                }
            }
            now
        });
        if !link.file {
            found.push((was, now));
        }
    }
    if changed {
        let _ = save_links(&links);
    }
    found
}

/// Writes into the list that what `link` leads to is at `now`, and its `fresh`
/// bookmark where the one it had has aged. Says whether the list changed: not where
/// the link has gone from it meanwhile, or was made anew.
fn note_place(links: &mut [Link], link: &Link, now: &str, fresh: Option<String>) -> bool {
    let kept = links
        .iter_mut()
        .find(|kept| kept.path == link.path && kept.bookmark == link.bookmark);
    let Some(kept) = kept else {
        return false;
    };
    let changed = kept.path != now || fresh.is_some();
    kept.path = now.to_string();
    if let Some(fresh) = fresh {
        kept.bookmark = fresh;
    }
    changed
}

/// Tries again to reach what could not be reached so far in this run (a drive that was
/// plugged in after the app started). Says which folders are at another place than
/// the one they were kept under, and where: the library is to follow them
/// (`Library::follow_folder`), as it does at the start of the app.
pub fn reach_linked_folders() -> Vec<(PathBuf, PathBuf)> {
    if !in_sandbox() {
        return Vec::new();
    }
    let mut links = load_links();
    {
        let reached = lock(&REACHED);
        links.retain(|link| {
            still_to_reach(
                &link.path,
                reached
                    .iter()
                    .map(|(path, url)| (path.as_str(), url.is_some())),
            )
        });
    }
    reach_and_keep(links)
        .into_iter()
        .filter_map(|(was, now)| Some((was, now?)))
        .filter(|(was, now)| was != now)
        .collect()
}

/// `folder` was taken into the library: from here on its link stands for what lies in
/// it, and the links to that (songs that were opened one by one) are let go. Not
/// before: a folder that is chosen and then not taken (it holds a folder that is in
/// the library already) is forgotten again, and the links to what lies in it are then
/// all the right there is to read that on later runs.
///
/// A folder of the library has a link of its own. Where it was not given one as it
/// was chosen (a link to a folder it lies in stood for it then), it is given one
/// now, while the app may read it: that outer link belongs to a folder that may be
/// forgotten again.
pub fn folder_added(folder: &Path) {
    if !in_sandbox() || in_own_container(folder) {
        return;
    }
    let at = resolved(folder);
    let _one = lock(&CHANGING);
    let mut links = load_links();
    let made = std::cell::Cell::new(false);
    let changed = take_folder(&mut links, folder, &at, || {
        let bookmark = bookmark_of(folder);
        made.set(bookmark.is_some());
        bookmark
    });
    if made.get() {
        note_made(&folder.to_string_lossy());
    }
    if changed {
        let _ = save_links(&links);
    }
}

/// Forgets the link to `folder` (it was taken out of the library, or chosen and not
/// taken into it) and gives the right to read it back. No other link is touched.
pub fn forget_linked_folder(folder: &Path) {
    if !in_sandbox() {
        return;
    }
    let at = resolved(folder);
    let same = |path: &Path| is_same(path, folder, &at);
    {
        let _one = lock(&CHANGING);
        let mut links = load_links();
        if drop_links_at(&mut links, folder, &at) {
            let _ = save_links(&links);
        }
    }
    // (What this run knows of the link, once the list is no longer held.)
    lock(&NOT_KEPT).retain(|path| !same(path));
    lock(&MADE).retain(|path| !same(Path::new(path)));
    lock(&REACHED).retain(|(path, url)| {
        let goes = same(Path::new(path));
        if goes && let Some(url) = url {
            // SAFETY: a plain call on the URL the right was given for.
            unsafe { url.stopAccessingSecurityScopedResource() };
        }
        !goes
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digits_come_back_as_the_bytes_they_were() {
        let bytes = [0u8, 1, 0x7f, 0x80, 0xff];
        assert_eq!(to_hex(&bytes), "00017f80ff");
        assert_eq!(from_hex("00017f80ff").as_deref(), Some(&bytes[..]));
        assert_eq!(from_hex("0"), None);
        assert_eq!(from_hex("zz"), None);
    }

    #[test]
    fn a_link_without_the_word_file_is_a_folder() {
        let links: Vec<Link> =
            serde_json::from_str(r#"[{"path":"/Volumes/Music","bookmark":"00"}]"#).unwrap();
        assert!(!links[0].file);
        let written = serde_json::to_string(&links).unwrap();
        assert!(!written.contains("file"), "{written}");
    }

    /// A folder's link stands for what lies in it once the folder is in the library,
    /// and not before; what is put again stands once, at the end.
    #[test]
    fn a_folder_that_was_added_takes_the_place_of_what_lies_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let album = dir.path().join("album");
        std::fs::create_dir(&album).unwrap();
        let song = album.join("song.flac");
        std::fs::write(&song, b"x").unwrap();
        let other = dir.path().join("other.flac");
        std::fs::write(&other, b"x").unwrap();

        let mut links = Vec::new();
        // (Outside the sandbox a bookmark with the right in it may not be made: the
        // rest is only looked at where one was.)
        if !put_link(&mut links, &song) {
            eprintln!("no bookmark could be made here: the order of links is not looked at");
            return;
        }
        assert!(put_link(&mut links, &other));
        assert!(links.iter().all(|link| link.file));
        // Chosen: the song in it keeps its own link for now.
        assert!(put_link(&mut links, &album));
        let (song, other, album) = (
            song.to_str().unwrap(),
            other.to_str().unwrap(),
            album.to_str().unwrap(),
        );
        assert_eq!(places(&links), [song, other, album]);
        assert!(!links[2].file);
        // Taken into the library: the folder's link is the one that is kept.
        let at = resolved(Path::new(album));
        assert!(drop_links_inside(&mut links, Path::new(album), &at));
        assert_eq!(places(&links), [other, album]);
        assert!(!drop_links_inside(&mut links, Path::new(album), &at));

        // The same file again stands once, at the end.
        assert!(put_link(&mut links, Path::new(other)));
        assert_eq!(places(&links), [album, other]);
    }

    /// Where a folder's own link is not in the list (no bookmark could be made of it,
    /// or the list could not be written), the links to what lies in it are all there
    /// is: they stay. A folder beside it whose name begins alike is another folder.
    #[test]
    fn links_inside_a_folder_go_only_where_its_own_link_stands_for_them() {
        let folder = Path::new("/Volumes/x/music");
        let mut links = vec![
            link_to("/Volumes/x/music/a.flac", true),
            link_to("/Volumes/x/music 2/b.flac", true),
            link_to("/Volumes/x/music/old", false),
        ];
        assert!(!drop_links_inside(&mut links, folder, folder));
        assert_eq!(links.len(), 3);
        // (A song of that name is no folder that could stand for anything.)
        links.push(link_to("/Volumes/x/music", true));
        assert!(!drop_links_inside(&mut links, folder, folder));
        links.pop();

        place_link(&mut links, link_to("/Volumes/x/music", false), folder);
        assert!(drop_links_inside(&mut links, folder, folder));
        assert_eq!(
            places(&links),
            ["/Volumes/x/music 2/b.flac", "/Volumes/x/music"]
        );
    }

    #[test]
    fn of_single_files_only_the_newest_are_kept() {
        let mut links = vec![link_to("/Volumes/x", false)];
        let mut let_go = 0;
        for n in 0..MOST_FILES + 2 {
            let path = format!("/Volumes/y/{n}.flac");
            let_go += place_link(&mut links, link_to(&path, true), Path::new(&path));
        }
        assert_eq!(let_go, 2, "and it is told how many had to go");
        assert_eq!(links.len(), 1 + MOST_FILES);
        assert_eq!(links[0].path, "/Volumes/x", "a folder is never let go");
        assert_eq!(links[1].path, "/Volumes/y/2.flac", "the oldest went");
    }

    /// A link that leads nowhere any more (its bookmark no longer resolves, its drive
    /// was away at start-up) stands for nothing: what is handed over beside it is
    /// kept anew. Choosing a folder again is how its link is mended, and a folder
    /// chosen inside one whose link is dead is not left to that dead link.
    #[test]
    fn a_link_that_leads_nowhere_stands_for_nothing_that_is_handed_over() {
        let mut links = vec![
            link_to("/Volumes/x/music", false),
            link_to("/Volumes/x/loose/song.flac", true),
        ];
        let (dead, live) = (|_: &Link| false, |_: &Link| true);
        let music = Path::new("/Volumes/x/music");
        let album = Path::new("/Volumes/x/music/album");
        let song = Path::new("/Volumes/x/loose/song.flac");
        for path in [music, album, song] {
            assert!(!covered(&links, dead, path, path), "{}", path.display());
            assert!(covered(&links, live, path, path), "{}", path.display());
        }
        // What nothing stands for is not covered, dead or alive.
        let other = Path::new("/Volumes/x/other");
        assert!(!covered(&links, live, other, other));
        // A song's link stands for that song, not for what lies beside it.
        let beside = Path::new("/Volumes/x/loose/other.flac");
        assert!(!covered(&links, live, beside, beside));

        // The folder that is chosen again takes the place of its dead link.
        let mut again = link_to("/Volumes/x/music", false);
        again.bookmark = "11".to_string();
        place_link(&mut links, again, music);
        assert_eq!(
            places(&links),
            ["/Volumes/x/loose/song.flac", "/Volumes/x/music"]
        );
        assert_eq!(links[1].bookmark, "11");
        // Of two links, the one that lives is what counts.
        let only_new = |link: &Link| link.bookmark == "11";
        assert!(covered(&links, only_new, album, album));
        assert!(!covered(&links, only_new, song, song));
    }

    /// A link lives when it was reached with the right given, or when its bookmark
    /// was made in this run; one that is only written in the list does not.
    #[test]
    fn a_link_lives_once_it_was_reached_or_made_in_this_run() {
        let link = link_to("/Volumes/never seen/in this run", false);
        assert!(!lives(&link));
        note_made(&link.path);
        assert!(lives(&link));
        lock(&MADE).retain(|path| *path != link.path);
        assert!(!lives(&link));
        // Reached, but the system did not give the right: nothing to stand on.
        lock(&REACHED).push((link.path.clone(), None));
        let lived = lives(&link);
        lock(&REACHED).retain(|(path, _)| *path != link.path);
        assert!(!lived);
    }

    /// A folder that is taken into the library while a link to a folder it lies in
    /// stood for it gets a link of its own: the outer folder may be chosen later and
    /// not taken, its link is then forgotten, and the library's folder must not be
    /// left without the right to be read on the next run.
    #[test]
    fn a_folder_of_the_library_gets_a_link_of_its_own() {
        let (outer, music) = (Path::new("/Volumes/x"), Path::new("/Volumes/x/music"));
        let mut links = vec![
            link_to("/Volumes/x", false),
            link_to("/Volumes/x/music/a.flac", true),
        ];
        assert!(take_folder(&mut links, music, music, || Some(
            "11".to_string()
        )));
        assert_eq!(places(&links), ["/Volumes/x", "/Volumes/x/music"]);
        assert!(!links[1].file);
        assert_eq!(links[1].bookmark, "11");
        // The outer folder is chosen and not taken: only its link goes.
        assert!(drop_links_at(&mut links, outer, outer));
        assert_eq!(places(&links), ["/Volumes/x/music"]);

        // A folder that has its link keeps it: none is made, nothing changes.
        assert!(!take_folder(&mut links, music, music, || panic!(
            "the folder has a link of its own"
        )));
        assert_eq!(links[0].bookmark, "11");

        // Where no bookmark can be made, the list stays as it is: the links to what
        // lies in the folder are all there is.
        let mut links = vec![
            link_to("/Volumes/x", false),
            link_to("/Volumes/x/music/a.flac", true),
        ];
        assert!(!take_folder(&mut links, music, music, || None));
        assert_eq!(places(&links), ["/Volumes/x", "/Volumes/x/music/a.flac"]);
    }

    /// The list is gone through while it is held, and its links are many (a thousand
    /// songs that were opened one by one, on drives that may answer slowly): the
    /// system is asked where a link leads only where its name already fits.
    #[test]
    fn a_link_of_another_name_is_not_looked_up_on_the_disk() {
        use std::cell::Cell;
        let folder = Path::new("/Volumes/x/music");
        let asked = Cell::new(0);
        let resolve = |path: &Path| {
            asked.set(asked.get() + 1);
            path.to_path_buf()
        };
        for n in 0..1000 {
            let song = format!("/Volumes/y/{n}.flac");
            assert!(!is_same_by(Path::new(&song), folder, folder, resolve));
        }
        assert_eq!(asked.get(), 0);
        // Spelled alike: it is the folder, and nothing is asked.
        assert!(is_same_by(folder, folder, folder, resolve));
        // (As the folder resolves, too.)
        let spelled = Path::new("/var/x/music");
        let at = Path::new("/private/var/x/music");
        assert!(is_same_by(at, spelled, at, resolve));
        assert_eq!(asked.get(), 0);
        // The same name elsewhere: the system says whether it is the same place.
        assert!(!is_same_by(
            Path::new("/Volumes/z/music"),
            folder,
            folder,
            resolve
        ));
        assert_eq!(asked.get(), 1);
        assert!(is_same_by(
            Path::new("/Volumes/link/music"),
            folder,
            folder,
            |_| folder.to_path_buf()
        ));
        // A whole list gone through for one folder: one question at most per link
        // that bears its name.
        let mut links: Vec<Link> = (0..1000)
            .map(|n| link_to(&format!("/Volumes/y/{n}.flac"), true))
            .collect();
        links.push(link_to("/Volumes/x/music", false));
        assert!(drop_links_at(&mut links, folder, folder));
        assert_eq!(links.len(), 1000);
    }

    fn link_to(path: &str, file: bool) -> Link {
        Link {
            path: path.to_string(),
            bookmark: "00".to_string(),
            file,
        }
    }

    fn places(links: &[Link]) -> Vec<&str> {
        links.iter().map(|link| link.path.as_str()).collect()
    }

    /// A folder that was chosen and is not taken into the library after all (it holds
    /// a folder that is in the library already) is forgotten again. The links to what
    /// lies in it are the only right the app has to read the library's folders on its
    /// next run: they must be there as they were.
    #[test]
    fn a_folder_that_is_forgotten_again_takes_no_other_link_with_it() {
        let outer = Path::new("/Volumes/x");
        let mut links = vec![
            link_to("/Volumes/x/music", false),
            link_to("/Volumes/x/loose/song.flac", true),
            link_to("/Volumes/y", false),
        ];
        place_link(&mut links, link_to("/Volumes/x", false), outer);
        assert!(drop_links_at(&mut links, outer, outer));
        assert_eq!(
            places(&links),
            [
                "/Volumes/x/music",
                "/Volumes/x/loose/song.flac",
                "/Volumes/y"
            ]
        );
        // Forgotten once: there is nothing more to forget.
        assert!(!drop_links_at(&mut links, outer, outer));
    }

    /// What the system says of a link that is reached is kept, also when it is reached
    /// after the app has started (a drive that is plugged in then): where a folder
    /// that was renamed is now, and the bookmark that takes the place of an aged one.
    #[test]
    fn the_new_place_of_a_link_is_written_into_the_list() {
        let mut links = vec![
            link_to("/Volumes/x/music", false),
            link_to("/Volumes/y", false),
        ];
        let link = link_to("/Volumes/x/music", false);
        // Where it was, by the bookmark it has: nothing to write.
        assert!(!note_place(&mut links, &link, "/Volumes/x/music", None));
        // Renamed.
        assert!(note_place(&mut links, &link, "/Volumes/x/songs", None));
        assert_eq!(places(&links), ["/Volumes/x/songs", "/Volumes/y"]);
        assert_eq!(links[0].bookmark, "00");
        // Its bookmark has aged.
        let link = link_to("/Volumes/x/songs", false);
        let fresh = Some("11".to_string());
        assert!(note_place(&mut links, &link, "/Volumes/x/songs", fresh));
        assert_eq!(links[0].bookmark, "11");
        // Made anew while the system was asked (the folder was chosen again): what
        // was said of the link before is not this one's.
        assert!(!note_place(&mut links, &link, "/Volumes/z", None));
        assert_eq!(places(&links), ["/Volumes/x/songs", "/Volumes/y"]);
        // Forgotten meanwhile: it does not come back.
        links.remove(0);
        assert!(!note_place(&mut links, &link, "/Volumes/z", None));
        assert_eq!(places(&links), ["/Volumes/y"]);
    }

    /// A link is looked for again without the system mounting a volume or showing a
    /// window of its own for it (neither can be seen from here: only that it is asked
    /// so), and a folder of this Mac is still found that way.
    #[test]
    fn a_link_is_reached_without_mounting_and_without_a_window() {
        let options = reach_options();
        for asked in [
            NSURLBookmarkResolutionOptions::WithSecurityScope,
            NSURLBookmarkResolutionOptions::WithoutUI,
            NSURLBookmarkResolutionOptions::WithoutMounting,
        ] {
            assert!(options.contains(asked), "{asked:?}");
        }

        let dir = tempfile::tempdir().unwrap();
        let mut links = Vec::new();
        if !put_link(&mut links, dir.path()) {
            eprintln!("no bookmark could be made here: reaching it is not looked at");
            return;
        }
        let reached = reach(&links[0]);
        // (The right that was asked for is given back: nothing here forgets the link.)
        lock(&REACHED).retain(|(path, url)| {
            let goes = *path == links[0].path;
            if goes && let Some(url) = url {
                // SAFETY: a plain call on the URL the right was given for.
                unsafe { url.stopAccessingSecurityScopedResource() };
            }
            !goes
        });
        let answer = reached.expect("a folder of this Mac is reached");
        assert_eq!(resolved(&answer.now), resolved(dir.path()));
    }

    /// A folder that was moved is told of only with the right to read it at its new
    /// place: without it the library could not follow, and the move would be told of
    /// once and no more.
    #[test]
    fn a_folder_that_may_not_be_read_is_not_told_as_moved() {
        let was = Path::new("/Volumes/x/music");
        let answer = |now: &str, given| Answer {
            now: now.into(),
            fresh: None,
            given,
        };
        let (here, there) = ("/Volumes/x/music", "/Volumes/x/songs");
        assert_eq!(answer(there, true).place(was), Some(there.into()));
        assert_eq!(answer(there, false).place(was), None);
        assert_eq!(answer(here, true).place(was), Some(here.into()));
        assert_eq!(answer(here, false).place(was), Some(here.into()));
    }

    #[test]
    fn outside_the_sandbox_nothing_is_kept_and_nothing_is_reached() {
        if in_sandbox() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        keep_access(&[dir.path().to_path_buf()]);
        assert_eq!(links_not_kept(), 0);
        assert!(restore_linked_folders(dir.path()).is_empty());
        assert!(reach_linked_folders().is_empty());
        folder_added(dir.path());
        forget_linked_folder(dir.path());
        assert!(!dir.path().join("linked-folders.json").exists());
    }
}
