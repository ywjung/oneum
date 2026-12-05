//! Reading and writing extended M3U (UTF-8, `.m3u8`) playlists.
use crate::model::Track;
use std::path::{Component, Path, PathBuf};

/// One playlist line that names a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct M3uEntry {
    /// The line as written in the playlist (reported back when it cannot be resolved).
    pub raw: String,
    /// Absolute local path, or `None` for entries that are not local files (e.g. URLs).
    pub path: Option<PathBuf>,
}

/// Decodes playlist (and CUE sheet) bytes: UTF-8 or UTF-16 (a byte order mark is
/// removed), or Korean in the code page of old Windows, which is what a plain `.m3u`
/// written there holds. Anything else line by line: a line that is UTF-8 as it is, any
/// other in the Western code page of Windows, where every byte is a character (a name
/// in it is found again; read as UTF-8 with what is invalid replaced, "Björk" would
/// name no file; and one such line leaves the others of the file as they were).
pub(crate) fn decode(bytes: &[u8]) -> String {
    super::legacy::decode_file(bytes).unwrap_or_else(|| {
        // (A byte order mark says UTF-8 for the lines that are; it is no part of the
        // first line.)
        let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
        bytes
            .split_inclusive(|b| *b == b'\n')
            .map(|line| match std::str::from_utf8(line) {
                Ok(text) => std::borrow::Cow::Borrowed(text),
                // Korean of old Windows where the line is that (told strictly: see
                // `legacy`), else the Western code page.
                Err(_) => std::borrow::Cow::Owned(
                    super::legacy::from_cp949(line)
                        .unwrap_or_else(|| super::legacy::from_windows_1252(line)),
                ),
            })
            .collect()
    })
}

/// Largest playlist file that is read. Real playlists are a few kilobytes; this keeps a
/// mistaken selection (a huge file, an HLS stream manifest dump) from being loaded whole.
pub(crate) const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Parses playlist text. Relative paths are resolved against `base_dir`; CRLF line ends
/// and `file://` URLs are accepted. Skipped: blank lines, `#EXT…` directives, and other
/// `#` lines unless they name an existing file (`#1 Hits/01.mp3` is a legal path).
///
/// File names may begin or end with spaces, so a line is first taken without its
/// surrounding whitespace and, if no such file exists but the line as written does,
/// as written.
///
/// A playlist is a file from anywhere, so what it names is not trusted: lines that
/// point at another machine are not followed (see [`is_remote`]), and no more than
/// [`MAX_ENTRIES`] lines are taken ([`parse_telling`] says when there were more).
#[cfg(test)]
pub(crate) fn parse(text: &str, base_dir: &Path) -> Vec<M3uEntry> {
    parse_telling(text, base_dir).entries
}

/// What [`parse_telling`] read.
pub(crate) struct Parsed {
    pub entries: Vec<M3uEntry>,
    /// The file named more than [`MAX_ENTRIES`] songs: reading stopped there, and
    /// what follows is in no list. (Blank lines and comments after the last entry
    /// that was taken are not "more".)
    pub cut_short: bool,
}

/// [`parse`], telling whether the file had more entries than are taken.
pub(crate) fn parse_telling(text: &str, base_dir: &Path) -> Parsed {
    parse_up_to(text, base_dir, MAX_ENTRIES)
}

fn parse_up_to(text: &str, base_dir: &Path, most: usize) -> Parsed {
    let exists = |path: &Option<PathBuf>| path.as_deref().is_some_and(Path::exists);
    let mut entries = Vec::new();
    let mut cut_short = false;
    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let trimmed = line.trim();
        if trimmed.is_empty() || is_directive(trimmed) {
            continue;
        }
        let mut path = resolve(trimmed, base_dir);
        if line != trimmed && !exists(&path) {
            let as_written = resolve(line, base_dir);
            if exists(&as_written) {
                path = as_written;
            }
        }
        if trimmed.starts_with('#') && !exists(&path) {
            continue; // a comment
        }
        if entries.len() >= most {
            tracing::warn!("playlist has more than {most} entries; the rest is ignored");
            cut_short = true;
            break;
        }
        entries.push(M3uEntry {
            raw: trimmed.to_string(),
            path,
        });
    }
    Parsed { entries, cut_short }
}

/// The most entries taken from one playlist. Every entry costs a look at the disk; a
/// file of millions of two-letter lines must not become minutes of that.
pub(crate) const MAX_ENTRIES: usize = 100_000;

/// True for a path on another machine that merely looking at would connect to: a
/// Windows share (`\\host\share\…`, where the system would also send the user's
/// credentials to that host) or device path, or the automounter's `/net/host/…` on
/// Unix. A playlist that came from somewhere must not be able to make the app do that.
/// (A share that is mounted, `/Volumes/…` or a drive letter, is a local path.)
fn is_remote(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        // Local is what begins with a drive letter and nothing else. Every other way
        // to begin a path reaches the system's devices, and the network is one of
        // them under more names than can be listed
        // (`\\?\GLOBALROOT\Device\Mup\host\share\…` is `\\host\share\…`).
        matches!(
            path.components().next(),
            Some(Component::Prefix(prefix)) if !matches!(
                prefix.kind(),
                Prefix::Disk(_) | Prefix::VerbatimDisk(_)
            )
        )
    }
    #[cfg(not(windows))]
    {
        let bytes = path.as_os_str().as_encoded_bytes();
        bytes.starts_with(b"//") || bytes.starts_with(b"/net/")
    }
}

/// The path, unless it leads to another machine. A playlist that itself lies on that
/// machine may name files next to it: the user has been there already.
fn local_only(path: PathBuf, base_dir: &Path) -> Option<PathBuf> {
    (!is_remote(&path) || path.starts_with(base_dir)).then_some(path)
}

/// True for a path that names a drive and no place on it (`C:song.mp3` on Windows):
/// the system reads it from wherever the program happens to stand on that drive, which
/// is nowhere a playlist can mean. Such a line names no file.
fn on_a_drive_without_a_root(path: &Path) -> bool {
    matches!(path.components().next(), Some(Component::Prefix(_))) && !path.has_root()
}

/// True for extended-M3U directives such as `#EXTM3U`, `#EXTINF:…`, `#EXT-X-…`.
fn is_directive(line: &str) -> bool {
    line.get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("#EXT"))
}

/// The path of `file:///C:/Music/a.mp3` is `/C:/Music/a.mp3`: on Windows the slash in
/// front of the drive letter is not part of the file's path.
fn strip_slash_before_drive(path: &mut Vec<u8>) {
    if let [b'/', drive, b':', ..] = path.as_slice()
        && drive.is_ascii_alphabetic()
    {
        path.remove(0);
    }
}

fn resolve(line: &str, base_dir: &Path) -> Option<PathBuf> {
    if let Some(prefix) = line.get(..7)
        && prefix.eq_ignore_ascii_case("file://")
    {
        let rest = &line[7..];
        let rest = match rest.get(..9) {
            Some(host) if host.eq_ignore_ascii_case("localhost") => &rest[9..],
            _ => rest,
        };
        if !rest.starts_with('/') {
            return None; // a file URL on another host
        }
        let mut bytes = percent_decode(rest);
        if cfg!(windows) {
            strip_slash_before_drive(&mut bytes);
        }
        let decoded = crate::platform::path_from_bytes(bytes);
        // (On Windows a path with a root and no drive is not a whole path yet: it
        // is on the drive the list is on.)
        let decoded = if decoded.is_absolute() {
            decoded
        } else {
            base_dir.join(decoded)
        };
        if on_a_drive_without_a_root(&decoded) {
            return None;
        }
        return local_only(lexical_normalize(&decoded), base_dir);
    }
    if is_url(line) {
        return None;
    }
    let path = Path::new(line);
    if on_a_drive_without_a_root(path) {
        return None;
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base_dir.join(path)
    };
    // Before anything looks at the disk.
    let absolute = local_only(lexical_normalize(&absolute), base_dir)?;
    if !absolute.exists() && line.contains('\\') {
        // Playlists written on Windows use backslashes for relative paths.
        let converted = line.replace('\\', "/");
        // Checked like the line itself before the disk is asked: with the slashes
        // turned, "..\..\net\host" is a path that leads off this machine.
        let candidate = local_only(lexical_normalize(&base_dir.join(converted)), base_dir);
        if let Some(candidate) = candidate.filter(|c| c.exists()) {
            return Some(candidate);
        }
    }
    Some(absolute)
}

/// True for `scheme://…` lines (http streams and the like).
fn is_url(line: &str) -> bool {
    line.split_once("://").is_some_and(|(scheme, _)| {
        !scheme.is_empty()
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    })
}

fn percent_decode(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = text.get(i + 1..i + 3)
            && let Ok(value) = u8::from_str_radix(hex, 16)
        {
            out.push(value);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// Removes `.` components and resolves `..` without touching the file system.
///
/// The path is put together as text, not name by name with `PathBuf::push`: on Windows
/// a name such as `C:` in the middle of a path would be taken for a drive when it is
/// pushed, and throw away everything before it (a line that began as a share on
/// another machine came out as a path on this one's drive).
pub(crate) fn lexical_normalize(path: &Path) -> PathBuf {
    use std::ffi::{OsStr, OsString};
    use std::path::MAIN_SEPARATOR_STR;
    let mut out = OsString::new();
    let mut rooted = false;
    let mut names: Vec<&OsStr> = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => {
                out.push(MAIN_SEPARATOR_STR);
                rooted = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                // `..` at the root stays at the root; in a relative path it is kept.
                if names.last().is_some_and(|name| *name != "..") {
                    names.pop();
                } else if !rooted {
                    names.push(OsStr::new(".."));
                }
            }
            Component::Normal(name) => names.push(name),
        }
    }
    for (index, name) in names.iter().enumerate() {
        if index > 0 {
            out.push(MAIN_SEPARATOR_STR);
        }
        out.push(name);
    }
    PathBuf::from(out)
}

/// Renders tracks as extended M3U with absolute paths.
pub(crate) fn render<'a>(tracks: impl Iterator<Item = &'a Track>) -> (String, usize) {
    let mut out = String::from("#EXTM3U\n");
    let mut count = 0;
    for track in tracks {
        let seconds = (track.duration_ms + 500) / 1000;
        let label = if track.artist.is_empty() {
            single_line(&track.title)
        } else {
            format!(
                "{} - {}",
                single_line(&track.artist),
                single_line(&track.title)
            )
        };
        out.push_str(&format!("#EXTINF:{seconds},{label}\n"));
        out.push_str(&path_line(&track.path));
        out.push('\n');
        count += 1;
    }
    (out, count)
}

/// A path as a playlist line: as it is, where a line can hold it. One that cannot (a
/// line break in a name, which would make two lines of it; bytes that are not UTF-8,
/// which would be lost) is written as a `file://` URL with those bytes percent-encoded,
/// which [`parse`] reads back to the same path.
fn path_line(path: &Path) -> String {
    match path.to_str() {
        Some(text) if !text.contains(['\n', '\r']) => text.to_string(),
        _ => file_url(path),
    }
}

/// `path` as a `file://` URL: `/Music/a\nb.mp3` is `file:///Music/a%0Ab.mp3`, and on
/// Windows `C:\Music\a.mp3` is `file:///C:/Music/a.mp3`.
fn file_url(path: &Path) -> String {
    let bytes = path.as_os_str().as_encoded_bytes();
    let mut url = String::from("file://");
    if !bytes.starts_with(b"/") {
        url.push('/');
    }
    for &byte in bytes {
        let byte = if cfg!(windows) && byte == b'\\' {
            b'/'
        } else {
            byte
        };
        if byte.is_ascii_alphanumeric() || b"/-_.~:".contains(&byte) {
            url.push(char::from(byte));
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    url
}

fn single_line(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file that is mostly UTF-8, with a byte order mark and one line of another
    /// code page: the mark is no part of the first line, and the line is read as
    /// what it is (Korean of old Windows, or the Western code page).
    /// A file with more entries than are taken: reading stops, and that is told.
    /// Blank lines and comments after the last entry that fits are not more entries.
    #[test]
    fn more_entries_than_are_taken_is_told() {
        let base = Path::new("/nowhere/at/all");
        let read = |text: &str| {
            let parsed = parse_up_to(text, base, 3);
            (parsed.entries.len(), parsed.cut_short)
        };
        assert_eq!(read("a.mp3\nb.mp3\n"), (2, false));
        assert_eq!(read("a.mp3\nb.mp3\nc.mp3"), (3, false));
        assert_eq!(
            read("a.mp3\nb.mp3\nc.mp3\n\n# the end\n#EXTINF:1,x\n  \r\n"),
            (3, false)
        );
        assert_eq!(read("a.mp3\nb.mp3\nc.mp3\nd.mp3\n"), (3, true));
        assert_eq!(
            read("#EXTM3U\na.mp3\n\nb.mp3\nc.mp3\n# note\nd.mp3\ne.mp3"),
            (3, true)
        );
        // The limit of real files is the one that is told of.
        let parsed = parse_telling("a.mp3\n", base);
        assert_eq!((parsed.entries.len(), parsed.cut_short), (1, false));
    }

    #[test]
    fn a_mixed_file_keeps_each_line_as_written() {
        let mut bytes = b"\xEF\xBB\xBF#EXTM3U\n".to_vec();
        bytes.extend_from_slice("음악/첫 곡.flac\n".as_bytes());
        bytes.extend_from_slice(b"Bj\xF6rk/a.flac\n");
        bytes.extend_from_slice(b"\xB9\xE3\xC6\xED\xC1\xF6.flac\n");
        let text = decode(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines,
            ["#EXTM3U", "음악/첫 곡.flac", "Björk/a.flac", "밤편지.flac"]
        );
    }

    #[test]
    fn lines_that_point_at_another_machine_are_not_followed() {
        let base = Path::new("/Users/me/Playlists");
        let path_of = |line: &str| parse(line, base).into_iter().next().and_then(|e| e.path);
        // Ordinary entries resolve as before.
        assert_eq!(path_of("a.mp3"), Some(base.join("a.mp3")));
        assert_eq!(
            path_of("/Volumes/NAS/Music/a.mp3"),
            Some(PathBuf::from("/Volumes/NAS/Music/a.mp3"))
        );
        assert_eq!(
            path_of("file:///Users/me/Music/a%20b.mp3"),
            Some(PathBuf::from("/Users/me/Music/a b.mp3"))
        );
        // A file URL on another host, and the automounter's way to any host.
        assert_eq!(path_of("file://evil.example/share/a.mp3"), None);
        #[cfg(not(windows))]
        {
            assert_eq!(path_of("/net/evil.example/share/a.mp3"), None);
            assert_eq!(path_of("file:///net/evil.example/share/a.mp3"), None);
            assert!(is_remote(Path::new("//evil.example/share/a.mp3")));
            assert!(!is_remote(Path::new("/network/a.mp3")) && !is_remote(Path::new("/Volumes/x")));
            // A playlist that lies there itself may name its neighbours.
            let there = Path::new("/net/nas/music");
            let entry = parse("/net/nas/music/album/a.mp3", there).remove(0);
            assert_eq!(
                entry.path,
                Some(PathBuf::from("/net/nas/music/album/a.mp3"))
            );
        }
        #[cfg(windows)]
        {
            for line in [
                r"\\evil.example\share\a.mp3",
                "//evil.example/share/a.mp3",
                "file:////evil.example/share/a.mp3",
                r"\\?\UNC\evil.example\share\a.mp3",
                r"\\.\pipe\x",
                // The same share by the names the system itself knows it under.
                r"\\?\GLOBALROOT\Device\Mup\evil.example\share\a.mp3",
                r"\\?\GLOBALROOT\Device\LanmanRedirector\evil.example\share\a.mp3",
            ] {
                assert_eq!(path_of(line), None, "{line}");
            }
            assert!(!is_remote(Path::new(r"C:\Music\a.mp3")));
            // A drive letter written the long way is still that drive.
            assert_eq!(
                path_of(r"\\?\C:\Music\a.mp3"),
                Some(PathBuf::from(r"\\?\C:\Music\a.mp3"))
            );
        }
        // The entry is still listed (it is reported as not found), just never looked at.
        assert_eq!(parse("file://evil.example/share/a.mp3", base).len(), 1);
    }

    /// A name with a line break in it would make two lines of one entry: such a path
    /// is written as a URL, and read back as the same path.
    #[cfg(unix)]
    #[test]
    fn a_path_that_a_line_cannot_hold_is_written_as_a_url() {
        use std::os::unix::ffi::OsStrExt;
        let base = Path::new("/nowhere");
        for path in [
            PathBuf::from("/Music/Album/a\nb.mp3"),
            PathBuf::from("/Music/Album/c\r\n100% d #1.mp3"),
            PathBuf::from(std::ffi::OsStr::from_bytes(b"/Music/\xb9\xe3\nx.mp3")),
        ] {
            let line = path_line(&path);
            assert!(
                line.starts_with("file:///") && !line.contains(['\n', '\r']),
                "{line}"
            );
            let entries = parse(&format!("#EXTM3U\n{line}\n"), base);
            assert_eq!(entries.len(), 1, "{line}");
            assert_eq!(entries[0].path.as_deref(), Some(path.as_path()), "{line}");
        }
        // Everything else is written as it is.
        let plain = Path::new("/Music/Album/01 #1 100%.mp3");
        assert_eq!(path_line(plain), "/Music/Album/01 #1 100%.mp3");
    }

    #[test]
    fn a_playlist_of_millions_of_lines_is_cut_short() {
        let text = "a\n".repeat(MAX_ENTRIES + 50);
        let entries = parse(&text, Path::new("/nowhere/at/all"));
        assert_eq!(entries.len(), MAX_ENTRIES);
    }

    #[test]
    fn windows_file_urls_lose_the_slash_before_the_drive() {
        let strip = |text: &str| {
            let mut bytes = text.as_bytes().to_vec();
            strip_slash_before_drive(&mut bytes);
            String::from_utf8(bytes).expect("utf-8")
        };
        assert_eq!(strip("/C:/Music/a.mp3"), "C:/Music/a.mp3");
        assert_eq!(strip("/d:/x"), "d:/x");
        // Anything else is left alone: a server path, a relative path, a lone slash.
        assert_eq!(strip("/Music/a.mp3"), "/Music/a.mp3");
        assert_eq!(strip("//server/share/a.mp3"), "//server/share/a.mp3");
        assert_eq!(strip("/1:/a"), "/1:/a");
        assert_eq!(strip("/"), "/");
        assert_eq!(strip(""), "");
    }

    #[test]
    fn decode_strips_bom_and_reads_other_bytes_in_the_western_code_page() {
        assert_eq!(decode(b"\xef\xbb\xbf#EXTM3U\n"), "#EXTM3U\n");
        assert_eq!(decode(b"a\xffb"), "a\u{ff}b");
        // Line by line: the lines in UTF-8 stay as they are.
        assert_eq!(
            decode(
                "/m/밤편지.mp3\n/m/Bj"
                    .bytes()
                    .chain(*b"\xF6rk.mp3\n")
                    .collect::<Vec<_>>()
                    .as_slice()
            ),
            "/m/밤편지.mp3\n/m/Björk.mp3\n"
        );
    }

    #[test]
    fn a_path_is_made_plain_without_asking_the_disk() {
        let plain = |path: &str| lexical_normalize(Path::new(path));
        assert_eq!(plain("/a/./b/../c"), Path::new("/a/c"));
        assert_eq!(plain("/../a"), Path::new("/a"));
        assert_eq!(plain("a/../../b"), Path::new("../b"));
        assert_eq!(plain("../../a"), Path::new("../../a"));
        assert_eq!(plain("a/b/.."), Path::new("a"));
        assert_eq!(plain(""), Path::new(""));
        // A name that looks like a drive stays a name where it stands.
        assert_eq!(plain("/a/C:/b"), Path::new("/a/C:/b"));
    }

    #[cfg(windows)]
    #[test]
    fn a_name_like_a_drive_inside_a_path_does_not_become_the_drive() {
        let plain = lexical_normalize(Path::new(r"\\server\share\x\C:\y"));
        assert!(is_remote(&plain), "{plain:?}");
        let base = Path::new(r"C:\Lists");
        let path_of = |line: &str| parse(line, base).into_iter().next().and_then(|e| e.path);
        assert_eq!(path_of(r"\\server\share\x\C:\y.mp3"), None);
        assert_eq!(
            path_of(r"sub\C:\y.mp3"),
            Some(PathBuf::from(r"C:\Lists\sub\C:\y.mp3"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_drive_without_a_place_on_it_names_no_file() {
        let base = Path::new(r"C:\Lists");
        let path_of = |line: &str| parse(line, base).into_iter().next().and_then(|e| e.path);
        assert_eq!(path_of("C:song.mp3"), None);
        assert_eq!(path_of("file:///D:song.mp3"), None);
        assert_eq!(
            path_of(r"D:\Music\a.mp3"),
            Some(PathBuf::from(r"D:\Music\a.mp3"))
        );
        // A root without a drive is on the drive of the list.
        assert_eq!(
            path_of("/Music/a.mp3"),
            Some(PathBuf::from(r"C:\Music\a.mp3"))
        );
        assert_eq!(
            path_of("file:///Music/a%20b.mp3"),
            Some(PathBuf::from(r"C:\Music\a b.mp3"))
        );
    }

    #[test]
    fn parses_comments_crlf_relative_and_urls() {
        let base = Path::new("/lists");
        let text = "#EXTM3U\r\n\
                    #EXTINF:253,아이유 - 밤편지\r\n\
                    /music/아이유/밤편지.flac\r\n\
                    \r\n\
                    # a comment\r\n\
                    sub/track 02.mp3\r\n\
                    ../other/./x.m4a\r\n\
                    file:///music/My%20Song%20%EC%95%84.mp3\r\n\
                    FILE://localhost/music/b.mp3\r\n\
                    file://server/share/c.mp3\r\n\
                    http://example.com/stream.mp3\r\n";
        let entries = parse(text, base);
        // (Compared as paths: Windows writes them with the other slash.)
        let paths: Vec<Option<&Path>> = entries.iter().map(|e| e.path.as_deref()).collect();
        assert_eq!(
            paths,
            [
                Some(Path::new("/music/아이유/밤편지.flac")),
                Some(Path::new("/lists/sub/track 02.mp3")),
                Some(Path::new("/other/x.m4a")),
                Some(Path::new("/music/My Song 아.mp3")),
                Some(Path::new("/music/b.mp3")),
                None,
                None,
            ]
        );
        assert_eq!(entries[1].raw, "sub/track 02.mp3");
        assert_eq!(entries[6].raw, "http://example.com/stream.mp3");
    }

    #[test]
    fn hash_names_and_padded_names_are_found_when_they_exist() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        std::fs::create_dir_all(base.join("#1 Hits")).unwrap();
        std::fs::write(base.join("#1 Hits/01.mp3"), b"x").unwrap();
        std::fs::write(base.join(" padded .mp3"), b"x").unwrap();
        std::fs::write(base.join("plain.mp3"), b"x").unwrap();
        let text = "#EXTM3U\n\
                    #EXTINF:1,x\n\
                    #1 Hits/01.mp3\n\
                    # not a file, just a remark\n\
                    #2 Hits/missing.mp3\n\
                    \x20padded .mp3\n\
                    \x20\x20plain.mp3\x20\r\n\
                    \x20gone .mp3\n";
        let entries = parse(text, base);
        let paths: Vec<PathBuf> = entries.iter().filter_map(|e| e.path.clone()).collect();
        assert_eq!(
            paths,
            [
                base.join("#1 Hits/01.mp3"),
                // The name really has the spaces: taken as written.
                base.join(" padded .mp3"),
                // Stray whitespace around a normal name is ignored.
                base.join("plain.mp3"),
                // Neither form exists: reported with the trimmed form.
                base.join("gone .mp3"),
            ]
        );
        assert_eq!(entries[3].raw, "gone .mp3");
    }

    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn a_playlist_in_the_old_korean_code_page_is_read() {
        // A plain .m3u written on Korean Windows: the name is CP949, not UTF-8.
        let bytes = b"#EXTM3U\n/music/\xb9\xe3\xc6\xed\xc1\xf6.mp3\n/music/ok.mp3\n";
        let entries = parse(&decode(bytes), Path::new("/lists"));
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0].path.as_deref(),
            Some(Path::new("/music/밤편지.mp3"))
        );
        assert_eq!(entries[1].path.as_deref(), Some(Path::new("/music/ok.mp3")));
        // UTF-8 with a byte order mark, as Windows editors write it.
        let marked = "\u{feff}/music/밤편지.mp3\n";
        assert_eq!(
            parse(&decode(marked.as_bytes()), Path::new("/lists"))[0]
                .path
                .as_deref(),
            Some(Path::new("/music/밤편지.mp3"))
        );
    }

    /// A list from Korean Windows whose only Korean is a syllable or two joined to
    /// Latin names ("IU의", "X파일", "Love는") is read as Korean all the same.
    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn korean_joined_to_latin_names_in_a_playlist_is_read() {
        let bytes = b"#EXTM3U\nIU\xC0\xC7 Palette.mp3\nX\xC6\xC4\xC0\xCF/Love\xB4\xC2.mp3\n";
        let entries = parse(&decode(bytes), Path::new("/lists"));
        let raw: Vec<&str> = entries.iter().map(|e| e.raw.as_str()).collect();
        assert_eq!(raw, ["IU의 Palette.mp3", "X파일/Love는.mp3"]);
        // One such line among Western ones, in a file that is neither as a whole.
        let mixed = b"Bj\xF6rk/a.flac\nTV\xBF\xA1.mp3\nCORA\xC7\xC3O.mp3\n";
        assert_eq!(decode(mixed), "Björk/a.flac\nTV에.mp3\nCORAÇÃO.mp3\n");
    }

    #[test]
    fn entries_in_another_code_page_are_kept_as_entries() {
        // Bytes that are neither UTF-8 nor Korean: read in the Western code page of
        // Windows. A name that is not there still comes out as an entry, so the caller
        // can report it as missing.
        let bytes = b"#EXTM3U\n/music/\xe9\x20\xe8.mp3\n/music/ok.mp3\n";
        let entries = parse(&decode(bytes), Path::new("/lists"));
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].raw, "/music/é è.mp3");
        assert!(entries[0].path.as_ref().is_some_and(|p| !p.exists()));
        assert_eq!(entries[1].path.as_deref(), Some(Path::new("/music/ok.mp3")));
    }

    /// A Western name in capitals whose two accented letters are the bytes of a
    /// Hangul syllable ("ÇÕ" is "합") names the folder it names, not a Korean one.
    #[test]
    fn a_western_name_in_capitals_is_not_read_as_korean() {
        assert_eq!(decode(b"CAN\xC7\xD5ES/01.mp3\n"), "CANÇÕES/01.mp3\n");
        let bytes = b"#EXTM3U\nCORA\xC7\xC3O/A\xC7\xC3O.mp3\n\xC4\xE4ni/P\xC4\xC4.mp3\n";
        let entries = parse(&decode(bytes), Path::new("/lists"));
        let raw: Vec<&str> = entries.iter().map(|e| e.raw.as_str()).collect();
        assert_eq!(raw, ["CORAÇÃO/AÇÃO.mp3", "Ääni/PÄÄ.mp3"]);
    }

    #[test]
    fn percent_sign_without_hex_is_kept() {
        assert_eq!(percent_decode("/a/100%.mp3"), b"/a/100%.mp3");
        assert_eq!(percent_decode("/a/%zz%41"), b"/a/%zzA");
    }

    #[test]
    fn names_with_colons_are_not_urls() {
        assert!(!is_url("Artist: Title.mp3"));
        assert!(!is_url("a b://c"));
        assert!(is_url("https://example.com/a.mp3"));
    }

    #[test]
    fn lexical_normalisation() {
        assert_eq!(
            lexical_normalize(Path::new("/a/b/../c/./d")),
            PathBuf::from("/a/c/d")
        );
        assert_eq!(lexical_normalize(Path::new("/../a")), PathBuf::from("/a"));
    }

    /// With its backslashes turned, a relative line can climb out and name the
    /// automounter's folder. It is not looked for there.
    #[cfg(not(windows))]
    #[test]
    fn a_backslash_path_does_not_lead_off_this_machine() {
        let dir = tempfile::tempdir().unwrap();
        let up = "..\\".repeat(dir.path().components().count() + 2);
        let line = format!("{up}net\\host\\share\\a.mp3");
        let entries = parse(&line, dir.path());
        assert_eq!(entries.len(), 1);
        let path = entries[0].path.as_ref().expect("a local name");
        assert!(path.starts_with(dir.path()), "{path:?}");
        // Checked without the disk: the turned path is one that is refused.
        let turned = lexical_normalize(&dir.path().join(line.replace('\\', "/")));
        assert!(turned.starts_with("/net/host"), "{turned:?}");
        assert!(local_only(turned, dir.path()).is_none());
        // The ordinary case still works: a Windows playlist next to its music.
        std::fs::create_dir_all(dir.path().join("Album")).unwrap();
        std::fs::write(dir.path().join("Album").join("a.mp3"), b"x").unwrap();
        let entries = parse("Album\\a.mp3", dir.path());
        assert_eq!(
            entries[0].path.as_deref(),
            Some(dir.path().join("Album").join("a.mp3").as_path())
        );
    }
}
