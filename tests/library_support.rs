//! Shared helpers for the `library_*` integration tests (included with `#[path]`).
//!
//! Audio fixtures are generated at test time: WAV files are written directly, other
//! formats are produced with `ffmpeg` when it is installed. Tests that need ffmpeg call
//! [`ffmpeg_or_skip`] and return early (with a note on stderr) when it is absent.
#![allow(dead_code)]

use oneum::library::{Library, LibraryPaths};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Generous upper bound for anything that waits on background work.
pub const TIMEOUT: Duration = Duration::from_secs(30);

/// The number of Windows' error for a file that another program has open and does not
/// share.
const SHARING_VIOLATION: i32 = 32;

/// A temporary directory with a music folder and the library's data/cache directories.
pub struct TestEnv {
    pub dir: tempfile::TempDir,
}

impl Default for TestEnv {
    fn default() -> Self {
        Self::new()
    }
}

impl TestEnv {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir_all(dir.path().join("music")).unwrap();
        TestEnv { dir }
    }

    pub fn music(&self) -> PathBuf {
        self.dir.path().join("music")
    }

    pub fn paths(&self) -> LibraryPaths {
        LibraryPaths {
            data_dir: self.dir.path().join("data"),
            cache_dir: self.dir.path().join("cache"),
        }
    }

    pub fn open(&self) -> Arc<Library> {
        Library::open(self.paths()).expect("open library").0
    }

    /// Opens the library, adds the music folder and waits for the first scan.
    pub fn open_scanned(&self) -> (Arc<Library>, i64) {
        let library = self.open();
        let root = library.add_folder(&self.music()).expect("add folder");
        wait_scan(&library);
        (library, root)
    }
}

/// The albums that are others now (their keys, before and now), told once.
pub fn albums_gone(library: &Library) -> Vec<(u64, u64)> {
    let (_, gone) = library.take_snapshot();
    gone.iter().map(|album| (album.before, album.now)).collect()
}

pub fn wait_scan(library: &Library) {
    assert!(
        library.wait_for_scan(TIMEOUT),
        "scan did not finish in time"
    );
}

pub fn rescan(library: &Library) {
    library.rescan();
    wait_scan(library);
}

/// Moves a file or a folder, or gives it another name. On Windows a folder cannot be
/// moved while a file in it is open, and the library reads files in the background
/// after a scan (their sound prints): tried again for a while.
pub fn move_to(from: impl AsRef<Path>, to: impl AsRef<Path>) {
    let (from, to) = (from.as_ref(), to.as_ref());
    tried_again(
        &format!("move {} to {}", from.display(), to.display()),
        |error| {
            error.kind() == std::io::ErrorKind::PermissionDenied
                || cfg!(windows) && error.raw_os_error() == Some(SHARING_VIOLATION)
        },
        || std::fs::rename(from, to),
    );
}

/// Makes `link` lead to the folder `target` (which need not be there): a symbolic link;
/// on Windows a junction, which anyone may make there and is what one meets in a music
/// folder. (A symbolic link takes a right there that few have.)
pub fn link_to_folder(target: impl AsRef<Path>, link: impl AsRef<Path>) {
    let (target, link) = (target.as_ref(), link.as_ref());
    assert!(target.is_absolute(), "a junction knows no other target");
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        // (With "\\" throughout: `mklink` takes "/" for the beginning of an option.)
        let plain = |path: &Path| std::path::absolute(path).unwrap();
        let output = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .args([plain(link), plain(target)])
            .stdin(Stdio::null())
            .output()
            .expect("run mklink");
        assert!(
            output.status.success(),
            "no junction {} to {}: {}",
            link.display(),
            target.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// Takes such a link away, and leaves what it leads to.
pub fn remove_link(link: impl AsRef<Path>) {
    #[cfg(unix)]
    std::fs::remove_file(link).unwrap();
    #[cfg(windows)]
    std::fs::remove_dir(link).unwrap();
}

/// Does `work`, and does it again for ten seconds where it fails by an error that
/// `may_pass`. Panics with `what` where it fails otherwise or for good.
fn tried_again<T>(
    what: &str,
    may_pass: impl Fn(&std::io::Error) -> bool,
    mut work: impl FnMut() -> std::io::Result<T>,
) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match work() {
            Ok(done) => return done,
            Err(error) if may_pass(&error) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(error) => panic!("could not {what}: {error}"),
        }
    }
}

/// Gives the file the time `modified`.
pub fn set_modified(path: &Path, modified: std::time::SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
}

/// A file that is there and cannot be read, until this is dropped: the right to read it
/// is taken away. Windows knows no such bit; there it is held open by a program that
/// shares it with nobody, which is how a file cannot be read there.
pub struct Unreadable {
    #[cfg(unix)]
    path: PathBuf,
    #[cfg(windows)]
    _held: std::fs::File,
}

impl Unreadable {
    pub fn new(path: &Path) -> Self {
        #[cfg(unix)]
        {
            set_mode(path, 0o000);
            Unreadable {
                path: path.to_path_buf(),
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // (The library may be reading it just now, as for `move_to`.)
            let held = tried_again(
                &format!("hold {}", path.display()),
                |error| error.raw_os_error() == Some(SHARING_VIOLATION),
                || std::fs::File::options().read(true).share_mode(0).open(path),
            );
            Unreadable { _held: held }
        }
    }
}

#[cfg(unix)]
impl Drop for Unreadable {
    fn drop(&mut self) {
        set_mode(&self.path, 0o644);
    }
}

#[cfg(unix)]
pub fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// `path` as the system resolves it, in the form the app gives such a path: links
/// followed, in the disk's spelling, and on Windows not in the verbatim form.
pub fn try_resolved(path: &Path) -> std::io::Result<PathBuf> {
    let real = path.canonicalize()?;
    Ok(
        match real.to_str().and_then(|text| text.strip_prefix(r"\\?\")) {
            Some(plain) => PathBuf::from(plain),
            None => real,
        },
    )
}

/// [`try_resolved`] for a path that is there.
pub fn resolved(path: &Path) -> PathBuf {
    try_resolved(path).unwrap()
}

/// Polls `condition` until it holds; panics with `what` after `timeout`.
pub fn wait_until(what: &str, timeout: Duration, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Writes a minimal 16-bit mono PCM WAV file of the given length. `info` entries are
/// RIFF INFO tags by chunk id, e.g. `("INAM", "title")`, `("IART", "artist")`,
/// `("IPRD", "album")`.
pub fn write_wav(path: &Path, millis: u32, info: &[(&str, &str)]) {
    write_wav_of(path, millis, 40, info);
}

/// [`write_wav`] with another sound: the triangle wave's period in samples (40 is
/// that of `write_wav`). Files of one length and format with different periods are
/// different music in the same shape.
pub fn write_wav_of(path: &Path, millis: u32, period: u32, info: &[(&str, &str)]) {
    write_wav_turning(path, millis, (millis, period), period, info);
}

/// [`write_wav_of`] whose sound changes on the way: the period is `first.1` for the
/// first `first.0` milliseconds and `then` after them. Two files with one start and
/// another `then` begin alike and are different music after.
pub fn write_wav_turning(
    path: &Path,
    millis: u32,
    first: (u32, u32),
    then: u32,
    info: &[(&str, &str)],
) {
    const SAMPLE_RATE: u32 = 8000;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let samples = SAMPLE_RATE * millis / 1000;
    let turn = SAMPLE_RATE * first.0 / 1000;
    let mut data = Vec::with_capacity(samples as usize * 2);
    for i in 0..samples {
        let period = if i < turn { first.1 } else { then };
        // A quiet triangle wave; the content only has to be valid PCM.
        let (phase, half) = ((i % period) as i32, (period / 2) as i32);
        let value = ((phase - half).abs() - half / 2) * (16_000 / half);
        data.extend_from_slice(&(value as i16).to_le_bytes());
    }

    let mut list = Vec::new();
    if !info.is_empty() {
        list.extend_from_slice(b"INFO");
        for (id, text) in info {
            assert_eq!(id.len(), 4, "INFO chunk ids have four characters");
            let mut value = text.as_bytes().to_vec();
            value.push(0);
            list.extend_from_slice(id.as_bytes());
            list.extend_from_slice(&(value.len() as u32).to_le_bytes());
            list.extend_from_slice(&value);
            if value.len() % 2 == 1 {
                list.push(0);
            }
        }
    }

    let mut body = Vec::new();
    body.extend_from_slice(b"WAVE");
    body.extend_from_slice(b"fmt ");
    body.extend_from_slice(&16u32.to_le_bytes());
    body.extend_from_slice(&1u16.to_le_bytes()); // PCM
    body.extend_from_slice(&1u16.to_le_bytes()); // mono
    body.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    body.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes()); // byte rate
    body.extend_from_slice(&2u16.to_le_bytes()); // block align
    body.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    if !list.is_empty() {
        body.extend_from_slice(b"LIST");
        body.extend_from_slice(&(list.len() as u32).to_le_bytes());
        body.extend_from_slice(&list);
    }
    body.extend_from_slice(b"data");
    body.extend_from_slice(&(data.len() as u32).to_le_bytes());
    body.extend_from_slice(&data);

    let mut file = Vec::with_capacity(body.len() + 8);
    file.extend_from_slice(b"RIFF");
    file.extend_from_slice(&(body.len() as u32).to_le_bytes());
    file.extend_from_slice(&body);
    std::fs::write(path, file).unwrap();
}

/// A tagged WAV: title, artist and album as RIFF INFO.
pub fn write_tagged_wav(path: &Path, millis: u32, title: &str, artist: &str, album: &str) {
    write_wav(
        path,
        millis,
        &[("INAM", title), ("IART", artist), ("IPRD", album)],
    );
}

/// Deterministic pseudo-random bytes (no dependency on a RNG crate or on the clock).
pub fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

fn ffmpeg_encoders() -> Option<String> {
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

pub fn has_encoder(name: &str) -> bool {
    ffmpeg_encoders().is_some_and(|list| {
        list.lines()
            .any(|line| line.split_whitespace().nth(1) == Some(name))
    })
}

/// True if ffmpeg is installed; otherwise prints why the calling test is skipped.
pub fn ffmpeg_or_skip(test: &str) -> bool {
    if ffmpeg_encoders().is_some() {
        return true;
    }
    eprintln!("note: `{test}` skipped: ffmpeg is not installed");
    false
}

/// Arguments selecting a Vorbis encoder: libvorbis if built in, else ffmpeg's native
/// (experimental, stereo-only) encoder. `None` if neither exists.
pub fn vorbis_args() -> Option<Vec<&'static str>> {
    if has_encoder("libvorbis") {
        Some(vec!["-c:a", "libvorbis"])
    } else if has_encoder("vorbis") {
        Some(vec![
            "-c:a",
            "vorbis",
            "-strict",
            "experimental",
            "-ac",
            "2",
        ])
    } else {
        None
    }
}

/// Encodes one second of a sine tone to `dest` with the given codec arguments, metadata
/// and (optionally) an attached cover picture.
pub fn ffmpeg_audio(
    dest: &Path,
    codec_args: &[&str],
    metadata: &[(&str, &str)],
    cover: Option<&Path>,
) {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("sine=frequency=440:duration=1:sample_rate=44100");
    if let Some(cover) = cover {
        cmd.arg("-i").arg(cover);
        cmd.args(["-map", "0:a", "-map", "1:v", "-c:v", "copy"]);
        cmd.args(["-disposition:v", "attached_pic"]);
        cmd.args(["-metadata:s:v", "comment=Cover (front)"]);
    }
    cmd.args(codec_args);
    for (key, value) in metadata {
        cmd.arg("-metadata").arg(format!("{key}={value}"));
    }
    cmd.arg(dest).stdin(Stdio::null());
    let output = cmd.output().expect("run ffmpeg");
    assert!(
        output.status.success(),
        "ffmpeg failed for {}: {}",
        dest.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Writes a PNG test image.
pub fn write_png(path: &Path, width: u32, height: u32) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let image = image::RgbImage::from_fn(width, height, |x, y| {
        image::Rgb([(x * 255 / width) as u8, (y * 255 / height) as u8, 90])
    });
    image.save(path).unwrap();
}
