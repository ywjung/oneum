//! Album artwork cache.
//!
//! Covers are stored once per distinct image as `<cache_dir>/art/<2 hex>/<16 hex>-2.jpg`,
//! downscaled to at most 600 px and turned upright. The id is the FNV-1a hash of the
//! embedded image bytes (or of path + size + mtime for a folder image), so all tracks of
//! an album share one file. The cache is disposable: a missing file is regenerated from
//! a track on demand.
//!
//! The `-2` says how the file was made (see [`FORM`]). A file named `<16 hex>.jpg` was
//! made by a version that left a picture as its pixels are stored, whatever the
//! picture said about which way is up. Such a cover is made again when its source is
//! at hand, and shown as it is while nothing can make it again.
//!
//! A cover's file is also read from outside, by its path: the system's display of
//! what is playing and a phone's widget are told it ([`ArtCache::file_to_read`]) and
//! read it when they please, a widget still after the app has gone. A file from
//! before that was handed out so is not taken away when its cover is made again: it
//! stays beside the new one until the player has told other covers
//! ([`ArtCache::told`]).
use super::ident::{Fnv1a, fnv1a64};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{ImageDecoder, ImageFormat, ImageReader, Limits};
use std::collections::HashSet;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Larger inputs are ignored (the track simply has no artwork).
const MAX_INPUT_BYTES: u64 = 20 * 1024 * 1024;
/// Images with more pixels are ignored.
const MAX_PIXELS: u64 = 40_000_000;
/// Upper bound for decoder allocations (40 MP RGBA is 160 MB).
const MAX_DECODE_ALLOC: u64 = 256 * 1024 * 1024;
/// Longest edge of cached covers.
const CACHE_EDGE_PX: u32 = 600;
const JPEG_QUALITY: u8 = 85;
/// What the name of a cover's file ends in, before `.jpg`: how the file was made.
/// Without it, the file was made before pictures were turned upright (see the module).
/// When covers are made in yet another way, this changes with it, and what
/// [`ArtCache::ensure`] takes over from before is to be looked at again.
const FORM: &str = "-2";
/// The cache is trimmed when it grows beyond this size …
const CACHE_LIMIT_BYTES: u64 = 512 * 1024 * 1024;
/// … down to this size, oldest files first.
const CACHE_TRIM_TARGET_BYTES: u64 = CACHE_LIMIT_BYTES / 10 * 8;
/// Unreferenced files younger than this are kept by the cleanup: they may belong to
/// tracks a running scan has not committed yet.
const CLEANUP_GRACE: Duration = Duration::from_secs(600);

const FOLDER_IMAGE_STEMS: [&str; 4] = ["cover", "folder", "front", "album"];
const FOLDER_IMAGE_EXTENSIONS: [&str; 3] = ["jpg", "jpeg", "png"];

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Decoded cover, ready to be uploaded as a texture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtImage {
    pub width: u32,
    pub height: u32,
    /// `width * height * 4` bytes, RGBA, row-major.
    pub rgba: Vec<u8>,
}

pub(crate) struct ArtCache {
    dir: PathBuf,
    /// Ids currently being written by some thread.
    busy: Mutex<HashSet<String>>,
    /// Signalled whenever an id leaves `busy`.
    idle: Condvar,
    /// Ids whose source turned out not to be a usable image (this session), so that the
    /// same broken picture is not decoded again for every track and every scan.
    unusable: Mutex<HashSet<String>>,
    /// Ids whose file was marked as used in this session (see `load_rgba`).
    used: Mutex<HashSet<String>>,
    /// The files from before that may be read from outside (see the module). Held
    /// whenever such a file is handed out, taken away or let go, so that none is
    /// taken away just as it is handed out.
    handed_out: Mutex<HandedOut>,
}

/// See [`ArtCache::handed_out`].
#[derive(Default)]
struct HandedOut {
    /// Ids of covers whose file from before was handed out to be read by its path
    /// and may still be read so (or was found beside its cover at start-up: an
    /// earlier run left it there for a reader, who may still have its path).
    held: HashSet<String>,
    /// The cover files the player told, last and the time before (`None`: no
    /// cover). What was told is taken up on another thread, so that the one before
    /// may still be read for a moment after the last was told.
    told: [Option<PathBuf>; 2],
    /// How often the player has told another cover than before, in this run.
    tellings: u64,
}

/// Marks an id as "being written" for as long as it lives; waiters are woken when it is
/// dropped, also if the writer panics.
struct BusyGuard<'a> {
    cache: &'a ArtCache,
    id: &'a str,
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        lock(&self.cache.busy).remove(self.id);
        self.cache.idle.notify_all();
    }
}

impl ArtCache {
    pub(crate) fn new(cache_dir: &Path) -> Self {
        ArtCache {
            dir: cache_dir.join("art"),
            busy: Mutex::new(HashSet::new()),
            idle: Condvar::new(),
            unusable: Mutex::new(HashSet::new()),
            used: Mutex::new(HashSet::new()),
            handed_out: Mutex::new(HandedOut::default()),
        }
    }

    /// Location of the cached JPEG for `art_id`. Ids that are not plain hex/alphanumeric
    /// map to a path inside the cache that never exists.
    pub(crate) fn path_for(&self, art_id: &str) -> PathBuf {
        self.file_named(art_id, FORM)
    }

    /// Where a version that did not turn pictures upright kept the cover of `art_id`.
    fn path_from_before(&self, art_id: &str) -> PathBuf {
        self.file_named(art_id, "")
    }

    fn file_named(&self, art_id: &str, form: &str) -> PathBuf {
        let safe: String = art_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(64)
            .collect();
        let shard = safe.get(..2).unwrap_or("__");
        if safe.len() < 2 || safe.len() != art_id.len() {
            return self.dir.join("__").join("invalid.jpg");
        }
        self.dir.join(shard).join(format!("{safe}{form}.jpg"))
    }

    /// Whether all there is of the cover of `art_id` is what a version before
    /// pictures were turned upright made of it.
    pub(crate) fn made_before(&self, art_id: &str) -> bool {
        !self.path_for(art_id).is_file() && self.path_from_before(art_id).is_file()
    }

    /// The file that holds the cover of `art_id` now: the cover, or, until that has
    /// been made again, the one made before pictures were turned upright (so that
    /// what reads the file itself, like the system's display of what is playing, is
    /// not left without a picture). The cover's own path if there is neither.
    pub(crate) fn file_for(&self, art_id: &str) -> PathBuf {
        let path = self.path_for(art_id);
        if path.is_file() {
            return path;
        }
        let before = self.path_from_before(art_id);
        if before.is_file() { before } else { path }
    }

    /// [`ArtCache::file_for`], for something that reads the file by itself, when it
    /// pleases (the system's display of what is playing, a widget). A file from
    /// before that is handed out here stays where it is when its cover is made
    /// again, until [`ArtCache::told`] has seen the player move on from it.
    pub(crate) fn file_to_read(&self, art_id: &str) -> PathBuf {
        let mut handed = lock(&self.handed_out);
        let path = self.file_for(art_id);
        if path != self.path_for(art_id) {
            handed.held.insert(art_id.to_string());
        }
        path
    }

    /// The player has told what it plays, with the cover file `path` (`None`:
    /// without a cover). The files from before that were handed out and are neither
    /// this one nor the one told before it are read by nobody any more: where the
    /// cover has been made again meanwhile, the old file goes; where not, it simply
    /// is the cover, as it was.
    ///
    /// Nothing goes before the player has told twice in this run: what an earlier
    /// run told last may be kept by a reader that outlives the app (a widget), and
    /// the first telling of this run is taken up on another thread.
    pub(crate) fn told(&self, path: Option<&Path>) {
        let mut handed = lock(&self.handed_out);
        if handed.told[0].as_deref() == path {
            return;
        }
        handed.told.swap(0, 1);
        handed.told[0] = path.map(Path::to_path_buf);
        handed.tellings += 1;
        if handed.tellings < 2 || handed.held.is_empty() {
            return;
        }
        let told = handed.told.clone();
        handed.held.retain(|id| {
            let before = self.path_from_before(id);
            if told.iter().flatten().any(|told| *told == before) {
                return true;
            }
            if self.path_for(id).is_file() {
                let _ = fs::remove_file(&before);
            }
            false
        });
    }

    /// Caches an embedded picture and returns its id, or `None` if the bytes are not a
    /// usable image.
    pub(crate) fn store_embedded(&self, bytes: &[u8]) -> Option<String> {
        if bytes.is_empty() || bytes.len() as u64 > MAX_INPUT_BYTES {
            return None;
        }
        let id = format!("{:016x}", fnv1a64(bytes));
        self.ensure(&id, || Some(bytes.to_vec())).then_some(id)
    }

    /// Id a folder image would get, without reading it.
    pub(crate) fn folder_image_id(image_path: &Path) -> Option<String> {
        let meta = fs::metadata(image_path).ok()?;
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_INPUT_BYTES {
            return None;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        let mut hasher = Fnv1a::new();
        hasher.write(b"folder\0");
        hasher.write(image_path.as_os_str().as_encoded_bytes());
        hasher.write(&meta.len().to_le_bytes());
        hasher.write(&mtime.to_le_bytes());
        Some(format!("{:016x}", hasher.finish()))
    }

    /// Caches a cover image file found next to the tracks and returns its id.
    pub(crate) fn store_folder_image(&self, image_path: &Path) -> Option<String> {
        let id = Self::folder_image_id(image_path)?;
        self.ensure(&id, || fs::read(image_path).ok()).then_some(id)
    }

    /// Makes sure the cache file for `id` exists, producing it from `source` if needed.
    /// Returns false if the image cannot be decoded or written.
    fn ensure(&self, id: &str, source: impl FnOnce() -> Option<Vec<u8>>) -> bool {
        let path = self.path_for(id);
        if path.is_file() {
            return true;
        }
        if lock(&self.unusable).contains(id) {
            return false;
        }
        {
            let mut busy = lock(&self.busy);
            if busy.contains(id) {
                // Another thread is producing this very image. Wait for it and report
                // what it achieved: if it failed, this caller must not hand out an id
                // without a file either (it can then fall back to a folder image).
                while busy.contains(id) {
                    busy = self.idle.wait(busy).unwrap_or_else(|e| e.into_inner());
                }
                drop(busy);
                return path.is_file();
            }
            busy.insert(id.to_string());
        }
        let _guard = BusyGuard { cache: self, id };
        let Some(bytes) = source() else {
            lock(&self.unusable).insert(id.to_string());
            return false;
        };
        let before = self.path_from_before(id);
        // A cover made before pictures were turned is the very cover that would be
        // made now when its picture needs no turning (nearly all): it only takes the
        // name, and a library's covers are not all decoded and packed again.
        if before.is_file()
            && orientation_of(&bytes) == Orientation::NoTransforms
            && self.take_the_name(id, &before, &path)
        {
            return true;
        }
        let Some(jpeg) = make_cover_jpeg(&bytes) else {
            lock(&self.unusable).insert(id.to_string());
            return false;
        };
        if write_cache_file(&path, &jpeg).is_err() {
            return false;
        }
        // The one made before has been made again: it is not kept beside the new
        // one, unless it was handed out and may still be read by its path.
        let handed = lock(&self.handed_out);
        if !handed.held.contains(id) {
            let _ = fs::remove_file(&before);
        }
        true
    }

    /// The cover in `before`, made before pictures were turned, becomes the cover in
    /// `path` as it is. Its file is renamed; one that was handed out to be read by
    /// its path stays where it is and gets a second name (a copy, where the file
    /// system gives no second name: a phone's does not let an app make one). False
    /// if that could not be done.
    fn take_the_name(&self, id: &str, before: &Path, path: &Path) -> bool {
        let handed = lock(&self.handed_out);
        if !handed.held.contains(id) {
            return fs::rename(before, path).is_ok();
        }
        fs::hard_link(before, path).is_ok()
            || fs::read(before)
                .and_then(|bytes| write_cache_file(path, &bytes))
                .is_ok()
    }

    /// Decodes the cached cover and scales it down so its longest edge is at most
    /// `max_px`. Returns `None` if the cache file is missing or unreadable; a file
    /// that is there but cannot be decoded is removed, so that the cover can be made
    /// again. (A cover made before pictures were turned upright is given while there
    /// is no other: whether it is to be made again first is the caller's to say.)
    pub(crate) fn load_rgba(&self, art_id: &str, max_px: u32) -> Option<ArtImage> {
        let path = self.file_for(art_id);
        let bytes = fs::read(&path).ok()?;
        // The file's date is when it was last looked at (once a session is fine
        // enough): when the cache has grown too large, what goes first is what has
        // not been seen for longest, not what happened to be made first.
        if lock(&self.used).insert(art_id.to_string())
            && let Ok(file) = fs::File::options().write(true).open(&path)
        {
            let _ = file.set_modified(SystemTime::now());
        }
        let Ok(image) = image::load_from_memory_with_format(&bytes, ImageFormat::Jpeg) else {
            let _ = fs::remove_file(&path);
            // A file from before that is kept beside the cover for a reader outside
            // is this very file under its old name where the cover only took the
            // new one: as little a picture, and it would be taken over again.
            let before = self.path_from_before(art_id);
            if before != path && fs::read(&before).is_ok_and(|kept| kept == bytes) {
                let _ = fs::remove_file(&before);
            }
            return None;
        };
        let max_px = max_px.max(1);
        let image = if image.width().max(image.height()) > max_px {
            image.resize(max_px, max_px, FilterType::Triangle)
        } else {
            image
        };
        let rgba = image.into_rgba8();
        Some(ArtImage {
            width: rgba.width(),
            height: rgba.height(),
            rgba: rgba.into_raw(),
        })
    }

    /// Whether the cover of `art_id` is there, made as covers are made now.
    #[cfg(test)]
    pub(crate) fn exists(&self, art_id: &str) -> bool {
        self.path_for(art_id).is_file()
    }

    /// Deletes cache files no track refers to and trims the cache to its size limit.
    /// Returns early when `stop` is set.
    pub(crate) fn cleanup(&self, referenced: &HashSet<String>, stop: &AtomicBool) {
        self.cleanup_to(referenced, stop, CACHE_LIMIT_BYTES, CACHE_TRIM_TARGET_BYTES);
    }

    /// [`ArtCache::cleanup`] with explicit sizes (so the trimming can be tested without
    /// writing half a gigabyte).
    fn cleanup_to(
        &self,
        referenced: &HashSet<String>,
        stop: &AtomicBool,
        limit_bytes: u64,
        target_bytes: u64,
    ) {
        struct Entry {
            path: PathBuf,
            size: u64,
            modified: SystemTime,
        }
        let now = SystemTime::now();
        let mut kept: Vec<Entry> = Vec::new();
        let mut removed = 0u64;
        let Ok(shards) = fs::read_dir(&self.dir) else {
            return;
        };
        for shard in shards.flatten() {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let Ok(files) = fs::read_dir(shard.path()) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                let Ok(meta) = file.metadata() else { continue };
                if !meta.is_file() {
                    continue;
                }
                let modified = meta.modified().unwrap_or(now);
                let is_cover = path.extension().is_some_and(|ext| ext == "jpg");
                // (Of either making: one from before pictures were turned upright
                // stays for as long as a track uses it, and counts like any other.)
                let stem = path.file_stem().and_then(|stem| stem.to_str());
                let id = stem.map(|stem| stem.strip_suffix(FORM).unwrap_or(stem));
                let in_use = is_cover && id.is_some_and(|id| referenced.contains(id));
                let old = now
                    .duration_since(modified)
                    .is_ok_and(|age| age > CLEANUP_GRACE);
                // A file from before that may be read from outside by its path is
                // left to the player (see `told`): one that was handed out in this
                // run, and one that an earlier run left beside its cover, whose path
                // a reader may have kept. It is the cover's picture under a second
                // name, and counts for nothing.
                if is_cover && let Some(id) = stem.filter(|stem| !stem.ends_with(FORM)) {
                    let mut handed = lock(&self.handed_out);
                    if handed.held.contains(id) {
                        continue;
                    }
                    if (in_use || !old) && self.path_for(id).is_file() {
                        handed.held.insert(id.to_string());
                        continue;
                    }
                }
                if !in_use && old {
                    if fs::remove_file(&path).is_ok() {
                        removed += 1;
                    }
                    continue;
                }
                kept.push(Entry {
                    path,
                    size: meta.len(),
                    modified,
                });
            }
        }

        let mut total: u64 = kept.iter().map(|e| e.size).sum();
        if total > limit_bytes {
            kept.sort_by_key(|e| e.modified);
            for entry in &kept {
                if total <= target_bytes {
                    break;
                }
                if fs::remove_file(&entry.path).is_ok() {
                    total = total.saturating_sub(entry.size);
                    removed += 1;
                }
            }
        }
        if removed > 0 {
            tracing::info!(removed, remaining_bytes = total, "artwork cache cleaned");
        }
    }
}

/// If the file name is one of `cover|folder|front|album.(jpg|jpeg|png)` (ignoring case),
/// its rank among them (lower is preferred).
pub(crate) fn cover_priority(path: &Path) -> Option<usize> {
    let stem = path.file_stem()?.to_str()?;
    let ext = path.extension()?.to_str()?;
    if !FOLDER_IMAGE_EXTENSIONS
        .iter()
        .any(|known| ext.eq_ignore_ascii_case(known))
    {
        return None;
    }
    FOLDER_IMAGE_STEMS
        .iter()
        .position(|known| stem.eq_ignore_ascii_case(known))
}

/// Whether a file has the name of an album's cover (see [`cover_priority`]).
pub fn cover_file(path: &Path) -> bool {
    cover_priority(path).is_some()
}

/// Finds `cover|folder|front|album.(jpg|jpeg|png)` in `dir`, ignoring case.
pub(crate) fn find_folder_image(dir: &Path) -> Option<PathBuf> {
    let files = fs::read_dir(dir).ok()?.flatten().map(|entry| entry.path());
    // (Only what has a cover's name is looked at: a folder can hold thousands of files,
    // and be on a network share.)
    preferred_cover(files.filter(|path| cover_priority(path).is_some() && path.is_file()))
}

/// The cover among the files of one folder. Of several of one rank (`cover.jpg` and
/// `cover.png`) it is the first by name, as in the scan's walk, which goes through a
/// folder by name and takes the first it meets: a disk lists its files in an order of
/// its own, and two answers to the one question would change a folder's cover from scan
/// to scan, and leave one that was cleaned from the cache without the picture it is
/// made of.
fn preferred_cover(files: impl Iterator<Item = PathBuf>) -> Option<PathBuf> {
    files
        .filter_map(|path| Some((cover_priority(&path)?, path)))
        .min()
        .map(|(_, path)| path)
}

/// How a picture is to be turned to stand upright: what a camera or a scanner wrote
/// beside the pixels (Exif). Nothing to turn when nothing is written, or nothing that
/// can be read.
fn orientation_of(bytes: &[u8]) -> Orientation {
    ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|reader| reader.into_decoder().ok())
        .and_then(|mut decoder| decoder.orientation().ok())
        .unwrap_or(Orientation::NoTransforms)
}

/// Decodes an image with bounded resources and re-encodes it as a cache JPEG, turned
/// upright (see [`orientation_of`]): what shows the cover later knows only its pixels.
fn make_cover_jpeg(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() as u64 > MAX_INPUT_BYTES {
        return None;
    }
    let (width, height) = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()?;
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_PIXELS {
        return None;
    }
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    let mut image = if width.max(height) > CACHE_EDGE_PX {
        image.resize(CACHE_EDGE_PX, CACHE_EDGE_PX, FilterType::CatmullRom)
    } else {
        image
    };
    // (Once it is small: a quarter turn copies the picture.)
    image.apply_orientation(orientation_of(bytes));
    let rgb = image.into_rgb8();
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, JPEG_QUALITY)
        .encode_image(&rgb)
        .ok()?;
    Some(jpeg)
}

fn write_cache_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("cache path has no parent"))?;
    fs::create_dir_all(dir)?;
    let temp = dir.join(format!(
        "{}-{}.tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = fs::write(&temp, bytes).and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgb, Rgba};

    fn png(width: u32, height: u32) -> Vec<u8> {
        let img = ImageBuffer::from_fn(width, height, |x, y| {
            Rgba([
                (x % 256) as u8,
                (y % 256) as u8,
                ((x + y) % 256) as u8,
                255u8,
            ])
        });
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, ImageFormat::Png).unwrap();
        out.into_inner()
    }

    fn jpeg(width: u32, height: u32) -> Vec<u8> {
        let img = ImageBuffer::from_fn(width, height, |x, y| {
            Rgb([(x % 256) as u8, (y % 256) as u8, 128u8])
        });
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, 90)
            .encode_image(&img)
            .unwrap();
        out
    }

    /// A JPEG whose left half is red and whose right half is blue.
    fn halves(width: u32, height: u32) -> Vec<u8> {
        let img = ImageBuffer::from_fn(width, height, |x, _| {
            if x < width / 2 {
                Rgb([220u8, 20, 20])
            } else {
                Rgb([20u8, 20, 220])
            }
        });
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, 90)
            .encode_image(&img)
            .unwrap();
        out
    }

    /// `jpeg` with a note beside its pixels (Exif) that says how the picture is to be
    /// turned to stand upright: 1 (as it is) to 8, as cameras and scanners write it.
    fn with_orientation(jpeg: &[u8], orientation: u8) -> Vec<u8> {
        assert_eq!(
            &jpeg[..2],
            &[0xFF, 0xD8],
            "a JPEG begins with its start mark"
        );
        let mut exif = b"Exif\0\0".to_vec();
        // The header of the block (big-endian, the directory follows at once), a
        // directory of one entry (the orientation: one 16-bit number), no further one.
        exif.extend_from_slice(b"MM\0\x2a\0\0\0\x08");
        exif.extend_from_slice(&[0, 1]);
        exif.extend_from_slice(&[0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, orientation, 0, 0]);
        exif.extend_from_slice(&[0, 0, 0, 0]);
        let mut out = vec![0xFF, 0xD8, 0xFF, 0xE1];
        out.extend_from_slice(&(exif.len() as u16 + 2).to_be_bytes());
        out.extend_from_slice(&exif);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    /// Whether the pixel of `image` at the given place is red rather than blue.
    fn is_red(image: &ArtImage, x: u32, y: u32) -> bool {
        let at = ((y * image.width + x) * 4) as usize;
        image.rgba[at] > 150 && image.rgba[at + 2] < 100
    }

    /// Where a version that named covers `<id>.jpg` kept the one of `id`: before
    /// pictures were turned upright.
    fn path_before(cache: &ArtCache, id: &str) -> PathBuf {
        cache.dir.join(&id[..2]).join(format!("{id}.jpg"))
    }

    /// Leaves in the cache what such a version made of `source`: the picture as its
    /// pixels are stored (`as_stored` is the same picture without the note), under the
    /// old name. Returns the cover's id.
    fn made_before(cache: &ArtCache, source: &[u8], as_stored: &[u8]) -> String {
        let id = format!("{:016x}", fnv1a64(source));
        let jpeg = make_cover_jpeg(as_stored).unwrap();
        let before = path_before(cache, &id);
        fs::create_dir_all(before.parent().unwrap()).unwrap();
        fs::write(&before, jpeg).unwrap();
        id
    }

    /// A PNG with a header claiming the given size but no pixel data.
    fn png_header_only(width: u32, height: u32) -> Vec<u8> {
        fn crc32(bytes: &[u8]) -> u32 {
            let mut crc = 0xffff_ffffu32;
            for &byte in bytes {
                crc ^= u32::from(byte);
                for _ in 0..8 {
                    crc = if crc & 1 != 0 {
                        (crc >> 1) ^ 0xedb8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        }
        fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
            let mut chunk = kind.to_vec();
            chunk.extend_from_slice(data);
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(&chunk);
            out.extend_from_slice(&crc32(&chunk).to_be_bytes());
        }
        let mut header = Vec::new();
        header.extend_from_slice(&width.to_be_bytes());
        header.extend_from_slice(&height.to_be_bytes());
        header.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA, no interlace
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        push_chunk(&mut out, b"IHDR", &header);
        push_chunk(&mut out, b"IDAT", &[]);
        push_chunk(&mut out, b"IEND", &[]);
        out
    }

    #[test]
    fn header_only_png_reports_dimensions() {
        // Guards the helper: the size check below must be what rejects the image.
        let dims = ImageReader::new(Cursor::new(png_header_only(8000, 6000)))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap();
        assert_eq!(dims, (8000, 6000));
    }

    #[test]
    fn embedded_image_is_downscaled_and_deduplicated() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ArtCache::new(dir.path());
        let source = png(1500, 1000);
        let id = cache.store_embedded(&source).unwrap();
        assert_eq!(id.len(), 16);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
        let path = cache.path_for(&id);
        assert_eq!(
            path,
            dir.path()
                .join("art")
                .join(&id[..2])
                .join(format!("{id}-2.jpg"))
        );
        let full = cache.load_rgba(&id, 4096).unwrap();
        assert_eq!((full.width, full.height), (600, 400));
        assert_eq!(full.rgba.len(), 600 * 400 * 4);

        // Same bytes: same id, the file is not rewritten.
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(cache.store_embedded(&source).unwrap(), id);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);

        let thumb = cache.load_rgba(&id, 64).unwrap();
        assert_eq!((thumb.width, thumb.height), (64, 43));
        assert_eq!(thumb.rgba.len(), 64 * 43 * 4);
    }

    #[test]
    fn concurrent_requests_for_one_image_agree_on_the_outcome() {
        use std::sync::Barrier;
        let dir = tempfile::tempdir().unwrap();
        let cache = ArtCache::new(dir.path());
        // A picture that decodes, and one that has a valid header but no pixel data:
        // every thread must see the same result as the one that did the work.
        for (bytes, expect_art) in [(png(700, 500), true), (png_header_only(700, 500), false)] {
            let barrier = Barrier::new(8);
            let results: Vec<Option<String>> = std::thread::scope(|scope| {
                let handles: Vec<_> = (0..8)
                    .map(|_| {
                        scope.spawn(|| {
                            barrier.wait();
                            cache.store_embedded(&bytes)
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            for result in &results {
                assert_eq!(result.is_some(), expect_art, "{results:?}");
                if let Some(id) = result {
                    assert!(cache.exists(id), "an id is only handed out with its file");
                }
            }
            assert!(lock(&cache.busy).is_empty());
        }
    }

    #[test]
    fn small_images_are_not_upscaled() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ArtCache::new(dir.path());
        let id = cache.store_embedded(&jpeg(120, 80)).unwrap();
        let image = cache.load_rgba(&id, 600).unwrap();
        assert_eq!((image.width, image.height), (120, 80));
    }

    /// A picture that says how it is to be turned (a photographed or scanned cover) is
    /// kept turned that way: what shows it later knows only the pixels.
    #[test]
    fn a_cover_is_kept_the_way_up_its_picture_says() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ArtCache::new(dir.path());
        let stored = halves(300, 200);
        // (The note, the size the cover then has, and where the red half then is.)
        for (orientation, size, red_at) in [
            (1u8, (300, 200), (40, 100)),
            // Mirrored left to right.
            (2, (300, 200), (260, 100)),
            // Upside down.
            (3, (300, 200), (260, 100)),
            // Lying on its side: a quarter turn clockwise stands it up.
            (6, (200, 300), (100, 40)),
            // On its other side.
            (8, (200, 300), (100, 260)),
        ] {
            let source = with_orientation(&stored, orientation);
            let id = cache.store_embedded(&source).unwrap();
            let image = cache.load_rgba(&id, 4096).unwrap();
            assert_eq!((image.width, image.height), size, "{orientation}");
            let (x, y) = red_at;
            assert!(is_red(&image, x, y), "{orientation}: red half");
            assert!(
                !is_red(&image, size.0 - 1 - x, size.1 - 1 - y),
                "{orientation}: blue half"
            );
        }
        // Without a note, and with one that says nothing known: as the pixels are.
        for source in [stored.clone(), with_orientation(&stored, 0)] {
            let id = cache.store_embedded(&source).unwrap();
            let image = cache.load_rgba(&id, 4096).unwrap();
            assert_eq!((image.width, image.height), (300, 200));
            assert!(is_red(&image, 40, 100) && !is_red(&image, 260, 100));
        }
    }

    /// A large picture is made small before it is turned, and comes out the same.
    #[test]
    fn a_large_cover_is_turned_too() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ArtCache::new(dir.path());
        let id = cache
            .store_embedded(&with_orientation(&halves(1500, 1000), 6))
            .unwrap();
        let image = cache.load_rgba(&id, 4096).unwrap();
        assert_eq!((image.width, image.height), (400, 600));
        assert!(is_red(&image, 200, 80) && !is_red(&image, 200, 520));
    }

    /// The cover that a version before this one made of such a picture lies on its
    /// side in the cache. It is made again when its source comes by (a scan, a
    /// regeneration), not taken for the cover because a file of its id is there.
    #[test]
    fn a_cover_made_before_pictures_were_turned_is_made_again() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ArtCache::new(dir.path());
        let stored = halves(300, 200);
        let source = with_orientation(&stored, 6);
        let id = made_before(&cache, &source, &stored);
        assert_eq!(cache.store_embedded(&source).as_deref(), Some(&*id));
        let image = cache.load_rgba(&id, 4096).unwrap();
        assert_eq!((image.width, image.height), (200, 300));
        assert!(is_red(&image, 100, 40) && !is_red(&image, 100, 260));
        // The one made before is not kept beside it.
        assert!(cache.exists(&id) && !path_before(&cache, &id).exists());
        assert!(!cache.made_before(&id));
    }

    /// Until it has been made again, the cover made before is what there is: it is
    /// told apart, and it is what is shown and what its file is.
    #[test]
    fn a_cover_made_before_is_what_there_is_until_it_is_made_again() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ArtCache::new(dir.path());
        let stored = halves(300, 200);
        let source = with_orientation(&stored, 6);
        let id = made_before(&cache, &source, &stored);
        assert!(cache.made_before(&id) && !cache.exists(&id));
        assert_eq!(cache.file_for(&id), path_before(&cache, &id));
        let image = cache.load_rgba(&id, 4096).unwrap();
        assert_eq!((image.width, image.height), (300, 200));

        assert_eq!(cache.store_embedded(&source).as_deref(), Some(&*id));
        assert!(!cache.made_before(&id));
        assert_eq!(cache.file_for(&id), cache.path_for(&id));

        // A cover that is not there at all is not one made before; its file is
        // where it would be.
        assert!(!cache.made_before("0123456789abcdef"));
        assert_eq!(
            cache.file_for("0123456789abcdef"),
            cache.path_for("0123456789abcdef")
        );
        // Neither is one that has been made again and is found beside a leftover.
        fs::write(path_before(&cache, &id), b"left over").unwrap();
        assert!(!cache.made_before(&id));
        assert_eq!(cache.file_for(&id), cache.path_for(&id));
    }

    /// A file that is there but is no picture goes when it is asked for, whichever
    /// way it was made: the cover can then be made again.
    #[test]
    fn a_cover_that_cannot_be_decoded_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ArtCache::new(dir.path());
        let id = cache.store_embedded(&jpeg(50, 50)).unwrap();
        fs::write(cache.path_for(&id), b"not a picture").unwrap();
        assert!(cache.load_rgba(&id, 64).is_none());
        assert!(!cache.exists(&id));

        fs::write(path_before(&cache, &id), b"not a picture").unwrap();
        assert!(cache.made_before(&id));
        assert!(cache.load_rgba(&id, 64).is_none());
        assert!(!path_before(&cache, &id).exists());
    }

    /// Nearly every cover made before is the cover that would be made now (its
    /// picture needs no turning). It takes the new name as it is: a library's covers
    /// are not all decoded and packed again after an update.
    #[test]
    fn a_cover_made_before_that_needs_no_turning_only_takes_the_name() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ArtCache::new(dir.path());
        for source in [jpeg(300, 200), with_orientation(&jpeg(300, 200), 1)] {
            let id = made_before(&cache, &source, &source);
            // (Its bytes are marked, to see that the same file is there afterwards.)
            let before = path_before(&cache, &id);
            let mut marked = fs::read(&before).unwrap();
            marked.extend_from_slice(b"the same file");
            fs::write(&before, &marked).unwrap();

            assert_eq!(cache.store_embedded(&source).as_deref(), Some(&*id));
            assert_eq!(fs::read(cache.path_for(&id)).unwrap(), marked);
            assert!(!before.exists());
            let image = cache.load_rgba(&id, 4096).unwrap();
            assert_eq!((image.width, image.height), (300, 200));
        }
    }

    #[test]
    fn undecodable_or_oversized_input_yields_no_art() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ArtCache::new(dir.path());
        assert_eq!(cache.store_embedded(b""), None);
        assert_eq!(cache.store_embedded(b"definitely not an image"), None);
        // A truncated PNG has a valid header but fails to decode.
        let mut truncated = png(300, 300);
        truncated.truncate(truncated.len() / 3);
        assert_eq!(cache.store_embedded(&truncated), None);
        // Too many pixels: rejected from the header alone, before any decoding.
        assert_eq!(cache.store_embedded(&png_header_only(8000, 6000)), None);
        // Too many bytes.
        let big = vec![0u8; MAX_INPUT_BYTES as usize + 1];
        assert_eq!(cache.store_embedded(&big), None);
        // Nothing was written.
        assert!(
            !dir.path().join("art").exists()
                || fs::read_dir(dir.path().join("art"))
                    .unwrap()
                    .next()
                    .is_none()
        );
    }

    #[test]
    fn missing_or_invalid_ids() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ArtCache::new(dir.path());
        assert!(cache.load_rgba("0123456789abcdef", 100).is_none());
        assert!(!cache.exists("0123456789abcdef"));
        // Ids cannot escape the cache directory.
        for bad in ["../../etc/passwd", "", "a", "ab/../cd", "/abs"] {
            let path = cache.path_for(bad);
            assert!(path.starts_with(dir.path().join("art")), "{bad}: {path:?}");
            assert!(cache.load_rgba(bad, 10).is_none());
        }
    }

    #[test]
    fn folder_image_lookup_and_id() {
        let dir = tempfile::tempdir().unwrap();
        let album = dir.path().join("album");
        fs::create_dir(&album).unwrap();
        assert_eq!(find_folder_image(&album), None);
        fs::write(album.join("notes.txt"), b"x").unwrap();
        fs::write(album.join("back.jpg"), jpeg(10, 10)).unwrap();
        assert_eq!(find_folder_image(&album), None);
        fs::write(album.join("Folder.JPG"), jpeg(700, 700)).unwrap();
        let found = find_folder_image(&album).unwrap();
        assert!(
            found
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .eq_ignore_ascii_case("folder.jpg")
        );

        let cache = ArtCache::new(&dir.path().join("cache"));
        let id = cache.store_folder_image(&found).unwrap();
        assert_eq!(ArtCache::folder_image_id(&found).as_deref(), Some(&*id));
        let image = cache.load_rgba(&id, 600).unwrap();
        assert_eq!((image.width, image.height), (600, 600));
        // "cover" wins over "folder".
        fs::write(album.join("cover.png"), png(20, 20)).unwrap();
        let found = find_folder_image(&album).unwrap();
        assert_eq!(found.file_name().unwrap(), "cover.png");
    }

    /// Of two pictures of one rank it is the same one whatever order the disk lists
    /// them in: the one the scan's walk, which goes by the names, comes to first. (Two
    /// answers made the cover change from scan to scan, and a cover file that had been
    /// cleaned away could not be made again.)
    #[test]
    fn the_folder_image_does_not_depend_on_the_order_of_the_disk() {
        let names = [
            "folder.png",
            "cover.png",
            "back.jpg",
            "cover.jpg",
            "cover.jpeg",
        ];
        let files = || {
            names
                .iter()
                .map(|name| Path::new("/music/album").join(name))
        };
        let picked = Some(PathBuf::from("/music/album/cover.jpeg"));
        for first in 0..names.len() {
            let turned = || files().cycle().skip(first).take(names.len());
            assert_eq!(preferred_cover(turned()), picked, "from {first} on");
            let back: Vec<PathBuf> = turned().collect();
            assert_eq!(preferred_cover(back.into_iter().rev()), picked);
        }
        assert_eq!(preferred_cover(files().take(1)), files().next());
        assert_eq!(preferred_cover(std::iter::empty()), None);
    }

    /// Covers made before pictures were turned upright are covers like the others to
    /// the cleanup: they stay while a track uses them, go when none does, and count
    /// towards the size the cache may have.
    #[test]
    fn covers_made_before_are_cleaned_up_like_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ArtCache::new(dir.path());
        // Four covers, each older than the next; the two oldest were made before.
        let sources: Vec<Vec<u8>> = (0..4u32).map(|n| jpeg(40 + n, 40)).collect();
        let ids: Vec<String> = sources
            .iter()
            .enumerate()
            .map(|(n, source)| match n < 2 {
                true => made_before(&cache, source, source),
                false => cache.store_embedded(source).unwrap(),
            })
            .collect();
        let file_of = |n: usize| match n < 2 {
            true => path_before(&cache, &ids[n]),
            false => cache.path_for(&ids[n]),
        };
        let age = |n: usize, seconds: u64| {
            let file = fs::File::options().write(true).open(file_of(n)).unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(seconds))
                .unwrap();
        };
        for n in 0..4 {
            age(n, 3600 * (4 - n as u64));
        }
        let there = || -> Vec<bool> { (0..4).map(|n| file_of(n).exists()).collect() };

        // In use: all stay, however old.
        let all: HashSet<String> = ids.iter().cloned().collect();
        cache.cleanup(&all, &AtomicBool::new(false));
        assert_eq!(there(), [true, true, true, true]);

        // Too large: the oldest go first, made before or not, down to the target.
        let size_of = |n: usize| fs::metadata(file_of(n)).unwrap().len();
        let total: u64 = (0..4).map(size_of).sum();
        let without_the_oldest = total - size_of(0);
        cache.cleanup_to(&all, &AtomicBool::new(false), total - 1, without_the_oldest);
        assert_eq!(there(), [false, true, true, true]);

        // No track uses the second and the third any more: both go.
        let used: HashSet<String> = [ids[3].clone()].into_iter().collect();
        cache.cleanup(&used, &AtomicBool::new(false));
        assert_eq!(there(), [false, false, false, true]);
    }

    /// What reads a cover's file by itself (the system's display of what is playing,
    /// a widget) was told the path of the cover made before. Making the cover again
    /// must not take that file away from under it: the file stays as it is until the
    /// player has told other covers, and goes then.
    #[test]
    fn a_cover_file_that_was_handed_out_stays_until_the_player_has_told_others() {
        for turned in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let cache = ArtCache::new(dir.path());
            let stored = halves(300, 200);
            let source = match turned {
                true => with_orientation(&stored, 6),
                false => stored.clone(),
            };
            let id = made_before(&cache, &source, &stored);
            let before = path_before(&cache, &id);
            let handed = cache.file_to_read(&id);
            assert_eq!(handed, before);
            cache.told(Some(&handed));
            let kept = fs::read(&before).unwrap();

            // Made again: the cover is the one made now, and the file that was
            // handed out is there as it was.
            assert_eq!(cache.store_embedded(&source).as_deref(), Some(&*id));
            assert!(cache.exists(&id) && !cache.made_before(&id));
            assert_eq!(fs::read(&handed).unwrap(), kept, "turned: {turned}");
            let image = cache.load_rgba(&id, 4096).unwrap();
            let upright = if turned { (200, 300) } else { (300, 200) };
            assert_eq!((image.width, image.height), upright);

            // The player tells the cover's file as it is now. What it told before
            // may still be read for a moment (it is told on another thread).
            let now = cache.file_to_read(&id);
            assert_eq!(now, cache.path_for(&id));
            cache.told(Some(&now));
            cache.told(Some(&now));
            assert!(before.is_file(), "turned: {turned}");
            // Another cover, or none: nothing reads the old file any more.
            cache.told(None);
            assert!(!before.exists() && cache.exists(&id), "turned: {turned}");
        }
    }

    /// A cover made before whose file was handed out and that is never made again
    /// (nothing to make it from) simply stays the cover: nothing of it goes when
    /// the player moves on.
    #[test]
    fn a_handed_out_cover_that_is_not_made_again_stays_the_cover() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ArtCache::new(dir.path());
        let source = jpeg(300, 200);
        let id = made_before(&cache, &source, &source);
        let before = path_before(&cache, &id);
        let handed = cache.file_to_read(&id);
        cache.told(Some(&handed));
        cache.told(None);
        cache.told(Some(Path::new("/another/cover.jpg")));
        assert!(before.is_file() && cache.made_before(&id));
        // No longer held for anyone, it takes the new name when its source comes by.
        assert_eq!(cache.store_embedded(&source).as_deref(), Some(&*id));
        assert!(!before.exists() && cache.exists(&id));
    }

    /// The cleanup leaves a cover file that was handed out to the player: it is
    /// not removed, not trimmed, and not counted towards the size the cache may
    /// have (it is the same picture under a second name, for a while). One that an
    /// earlier run left beside its cover is not taken away at start-up either (a
    /// widget may have kept its path): it goes when the player has told other
    /// covers in this run.
    #[test]
    fn the_cleanup_leaves_a_handed_out_cover_file_to_the_player() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ArtCache::new(dir.path());
        let source = jpeg(300, 200);
        let id = made_before(&cache, &source, &source);
        let before = path_before(&cache, &id);
        cache.file_to_read(&id);
        assert_eq!(cache.store_embedded(&source).as_deref(), Some(&*id));
        let other = cache.store_embedded(&jpeg(310, 200)).unwrap();
        let age = |path: &Path, seconds: u64| {
            let file = fs::File::options().write(true).open(path).unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(seconds))
                .unwrap();
        };
        // (Each file by itself, where the old name is not a second name for the
        // same file: the old one is the oldest.)
        age(&cache.path_for(&other), 3600);
        age(&cache.path_for(&id), 7200);
        age(&before, 3 * 3600);
        let size = |path: &Path| fs::metadata(path).unwrap().len();
        let covers = size(&cache.path_for(&id)) + size(&cache.path_for(&other));

        // The cache is exactly as large as it may be without the file that is
        // left to the player: nothing is trimmed.
        let all: HashSet<String> = [id.clone(), other.clone()].into_iter().collect();
        cache.cleanup_to(&all, &AtomicBool::new(false), covers, 0);
        assert!(before.is_file() && cache.exists(&id) && cache.exists(&other));
        // And no track using the cover any more does not take it from the player.
        let none = HashSet::new();
        cache.cleanup_to(&none, &AtomicBool::new(false), covers, 0);
        assert!(before.is_file());
        assert!(!cache.exists(&id) && !cache.exists(&other));

        // The next run finds the old file beside the cover (made again here).
        assert_eq!(cache.store_embedded(&source).as_deref(), Some(&*id));
        age(&cache.path_for(&id), 7200);
        let cache = ArtCache::new(dir.path());
        let all: HashSet<String> = [id.clone()].into_iter().collect();
        cache.cleanup(&all, &AtomicBool::new(false));
        assert!(before.is_file() && cache.exists(&id));
        // The player tells this run's first cover, then another: the old file goes.
        cache.told(Some(&cache.path_for(&id)));
        assert!(before.is_file());
        cache.told(None);
        assert!(!before.exists() && cache.exists(&id));

        // One that no track uses and that nobody was handed is removed with its
        // cover, like any other file of the cache.
        fs::write(&before, fs::read(cache.path_for(&id)).unwrap()).unwrap();
        age(&before, 3 * 3600);
        age(&cache.path_for(&id), 7200);
        let cache = ArtCache::new(dir.path());
        cache.cleanup(&HashSet::new(), &AtomicBool::new(false));
        assert!(!before.exists() && !cache.exists(&id));
    }

    /// A cover that is no picture goes when it is asked for, and with it the file
    /// kept beside it for a reader outside where that is the same file: it would
    /// only be taken over again, and asked for again, without end.
    #[test]
    fn a_broken_cover_is_not_taken_over_again_from_the_file_kept_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ArtCache::new(dir.path());
        let source = jpeg(300, 200);
        let id = made_before(&cache, &source, &source);
        let before = path_before(&cache, &id);
        fs::write(&before, b"not a picture").unwrap();
        cache.file_to_read(&id);
        assert_eq!(cache.store_embedded(&source).as_deref(), Some(&*id));
        assert!(before.is_file() && cache.exists(&id));
        assert!(cache.load_rgba(&id, 64).is_none());
        assert!(!before.exists() && !cache.exists(&id));
        // Made from its source the next time, it is a picture.
        assert_eq!(cache.store_embedded(&source).as_deref(), Some(&*id));
        assert!(cache.load_rgba(&id, 64).is_some());

        // A good picture kept beside a cover that broke by itself is left alone.
        let turned = with_orientation(&halves(300, 200), 6);
        let id = made_before(&cache, &turned, &halves(300, 200));
        let before = path_before(&cache, &id);
        cache.file_to_read(&id);
        assert_eq!(cache.store_embedded(&turned).as_deref(), Some(&*id));
        fs::write(cache.path_for(&id), b"not a picture").unwrap();
        assert!(cache.load_rgba(&id, 64).is_none());
        assert!(before.is_file() && !cache.exists(&id));
    }

    #[test]
    fn cleanup_removes_only_old_unreferenced_files() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ArtCache::new(dir.path());
        let keep = cache.store_embedded(&jpeg(50, 50)).unwrap();
        let fresh = cache.store_embedded(&jpeg(60, 60)).unwrap();
        let stale = cache.store_embedded(&jpeg(70, 70)).unwrap();
        let hour_ago = SystemTime::now() - Duration::from_secs(3600);
        for id in [&keep, &stale] {
            let file = fs::File::options()
                .write(true)
                .open(cache.path_for(id))
                .unwrap();
            file.set_modified(hour_ago).unwrap();
        }
        let referenced: HashSet<String> = [keep.clone()].into_iter().collect();
        cache.cleanup(&referenced, &AtomicBool::new(false));
        assert!(cache.exists(&keep), "referenced file must stay");
        assert!(cache.exists(&fresh), "recent file must stay");
        assert!(!cache.exists(&stale), "old unreferenced file must go");
    }

    #[test]
    fn an_oversized_cache_is_trimmed_oldest_first_down_to_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ArtCache::new(dir.path());
        // Six covers in use, each a little older than the next.
        let ids: Vec<String> = (0..6u32)
            .map(|n| cache.store_embedded(&jpeg(40 + n, 40)).unwrap())
            .collect();
        let size_of = |id: &String| fs::metadata(cache.path_for(id)).unwrap().len();
        for (age, id) in ids.iter().enumerate() {
            let file = fs::File::options()
                .write(true)
                .open(cache.path_for(id))
                .unwrap();
            let modified = SystemTime::now() - Duration::from_secs(60 * (6 - age as u64));
            file.set_modified(modified).unwrap();
        }
        let referenced: HashSet<String> = ids.iter().cloned().collect();
        let total: u64 = ids.iter().map(size_of).sum();

        // Under the limit: nothing happens, even though everything is "old".
        cache.cleanup_to(&referenced, &AtomicBool::new(false), total, total / 2);
        assert!(ids.iter().all(|id| cache.exists(id)));

        // Over the limit: the oldest go first, and only until the target is reached.
        let newest_two: u64 = ids[4..].iter().map(size_of).sum();
        cache.cleanup_to(&referenced, &AtomicBool::new(false), total - 1, newest_two);
        let left: Vec<bool> = ids.iter().map(|id| cache.exists(id)).collect();
        assert_eq!(left, [false, false, false, false, true, true]);

        // A cover that was trimmed although a track uses it is simply made again.
        let again = cache.store_embedded(&jpeg(40, 40)).unwrap();
        assert_eq!(again, ids[0]);
        assert!(cache.exists(&ids[0]));
    }

    /// A cover that was looked at counts as new: what goes first from a cache that
    /// has grown too large is what nobody has seen for longest.
    #[test]
    fn a_cover_that_was_looked_at_is_trimmed_last() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ArtCache::new(dir.path());
        let ids: Vec<String> = (0..4u32)
            .map(|n| cache.store_embedded(&jpeg(40 + n, 40)).unwrap())
            .collect();
        for (age, id) in ids.iter().enumerate() {
            let file = fs::File::options()
                .write(true)
                .open(cache.path_for(id))
                .unwrap();
            let modified = SystemTime::now() - Duration::from_secs(3600 * (4 - age as u64));
            file.set_modified(modified).unwrap();
        }
        // The oldest of them is shown.
        assert!(cache.load_rgba(&ids[0], 64).is_some());
        let size_of = |id: &String| fs::metadata(cache.path_for(id)).unwrap().len();
        let referenced: HashSet<String> = ids.iter().cloned().collect();
        let total: u64 = ids.iter().map(size_of).sum();
        let keep_two = size_of(&ids[0]) + size_of(&ids[3]);
        cache.cleanup_to(&referenced, &AtomicBool::new(false), total - 1, keep_two);
        let left: Vec<bool> = ids.iter().map(|id| cache.exists(id)).collect();
        assert_eq!(left, [true, false, false, true]);
    }
}
