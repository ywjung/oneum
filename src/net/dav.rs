//! A folder of a NAS that is shared over WebDAV: what it holds.
//!
//! One question is asked (`PROPFIND` with `Depth: 1`), and its answer names the
//! folder's files and folders with their addresses. Reading a file is an ordinary
//! `GET`, as for a media server's file (`http::open_web`). Nothing is ever written.
//!
//! The answer comes from the network: its size, the number of entries taken from it
//! and the length of a name are limited, and an address in it that leads away from
//! the server it came from is left out.
use super::http::{self, Access, Limits, Url};
use super::xml::{self, Event};
use super::{NetError, capped};

/// What reading an answer fails with when it is not a listing at all (the address
/// is some other page of the server).
pub const NOT_A_LISTING: &str = "not the answer to a listing";
/// The largest answer to a listing that is read…
const MAX_LISTING_BYTES: u64 = 16 << 20;
/// …and the most entries taken from it.
pub const MAX_ENTRIES: usize = 10_000;
/// A name is cut at this many characters.
const MAX_NAME_CHARS: usize = 255;

const QUESTION: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:propfind xmlns:D=\"DAV:\"><D:prop>\
<D:resourcetype/><D:getcontentlength/>\
</D:prop></D:propfind>";

/// A file or a folder in a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Its name, as it is written in its address (decoded).
    pub name: String,
    /// Its address, as it is asked for.
    pub url: String,
    pub folder: bool,
    /// A file's size, when the server says it.
    pub size: Option<u64>,
}

/// What the folder at `url` holds: folders first, each kind by name (numbers in names
/// by their value, so that "2" comes before "10").
pub fn list(url: &str, access: &Access<'_>) -> Result<Vec<Entry>, NetError> {
    listing(url, access).map(|listing| listing.entries)
}

/// What a folder holds, and the folder's own address as its server names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    pub entries: Vec<Entry>,
    /// The address of the folder itself. It is the one that was asked, unless the
    /// server sent the request on to another of its addresses: what is in the folder
    /// lies under this one. Never a folder that holds the one that was asked for,
    /// and never one the server only names in its answer (see [`read_listing`]):
    /// whoever keeps the folder by this address gives its name and password to
    /// what lies under it.
    pub place: String,
    /// The folder holds more than [`MAX_ENTRIES`]: the rest was not taken. What was is
    /// what the server named first, in whatever order it has.
    pub cut: bool,
}

/// [`list`], with the folder's own address.
pub fn listing(url: &str, access: &Access<'_>) -> Result<Listing, NetError> {
    listing_within(url, access, &Limits::new(MAX_LISTING_BYTES))
}

fn listing_within(url: &str, access: &Access<'_>, limits: &Limits) -> Result<Listing, NetError> {
    let asked = Url::parse_web(url)?;
    let headers = [
        ("Depth", "1"),
        ("Content-Type", "application/xml; charset=utf-8"),
    ];
    let (status, body, answered) = super::asked_twice(|| {
        let question = QUESTION.as_bytes();
        http::send("PROPFIND", url, &headers, question, limits, access)
    })?;
    if status != 207 {
        return Err(NetError::Status(status));
    }
    let base = answered_folder(asked, answered)?;
    let mut listing = read_listing(&String::from_utf8_lossy(&body), &base)?;
    listing.entries.sort_by(|a, b| {
        b.folder
            .cmp(&a.folder)
            .then_with(|| natural_key(&a.name).cmp(&natural_key(&b.name)))
    });
    Ok(listing)
}

/// The folder an answer is the listing of: the address that was asked, or the one
/// its server sent the request on to (`answered`).
///
/// Only another address of the same server counts: name, password and a trusted
/// certificate stay with the server that was asked, and what another server
/// answered is read as if that one had. And no folder that holds the one that was
/// asked for (the folder above it, the server's root): taken for the folder, it
/// would be kept in its place, and name and password would go with all that lies in
/// it. A server that sends a folder there is not followed.
fn answered_folder(asked: Url, answered: Url) -> Result<Url, NetError> {
    if answered.origin() != asked.origin() {
        return Ok(asked);
    }
    // (As places, each ending where a folder ends: `/mus/` does not hold `/music/`.)
    let folder = |url: &Url| format!("{}/", url.place().trim_end_matches('/'));
    let (wanted, given) = (folder(&asked), folder(&answered));
    if wanted != given && wanted.starts_with(&given) {
        return Err(NetError::BadAddress);
    }
    Ok(answered)
}

/// A name as it is ordered: lower case, with every run of digits as its number.
fn natural_key(name: &str) -> Vec<(u8, u64, String)> {
    let mut key = Vec::new();
    let mut chars = name.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_ascii_digit() {
            let mut number = 0u64;
            while let Some(d) = chars.peek().and_then(|c| c.to_digit(10)) {
                number = number.saturating_mul(10).saturating_add(u64::from(d));
                chars.next();
            }
            key.push((0, number, String::new()));
        } else {
            let mut text = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_ascii_digit() {
                    break;
                }
                text.extend(c.to_lowercase());
                chars.next();
            }
            key.push((1, 0, text));
        }
    }
    key
}

/// `%41` and the like in one segment of a path, as the bytes they stand for (what is
/// no valid escape stays as written; what is no UTF-8 afterwards is replaced).
pub(crate) fn decoded(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        match (
            bytes[i],
            bytes.get(i + 1).copied(),
            bytes.get(i + 2).copied(),
        ) {
            (b'%', Some(a), Some(b)) if hex(a).is_some() && hex(b).is_some() => {
                out.push((hex(a).unwrap_or(0) * 16 + hex(b).unwrap_or(0)) as u8);
                i += 3;
            }
            (byte, ..) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The path of an address without its query, and without the slash a folder's ends
/// with.
fn trimmed(path: &str) -> &str {
    let path = path.split('?').next().unwrap_or(path);
    path.strip_suffix('/').unwrap_or(path)
}

/// The entries of a `multistatus` answer to a listing of `base` (the address that
/// gave the answer), as the server orders them. The folder itself (which the answer
/// names too) is left out, and so is everything that is not directly in it or not on
/// the same server.
///
/// A server may name the folder by another path than the one it answered at: it
/// stands behind another server, which hands it the requests under `/webdav/`, say,
/// without that beginning. Such a name is no address of the folder (at that path
/// the server in front has something else, or nothing). The folder stays `base`,
/// and what it holds is asked for in it, by the last step of its name.
fn read_listing(text: &str, base: &Url) -> Result<Listing, NetError> {
    #[derive(Default)]
    struct Response {
        href: Option<String>,
        folder: bool,
        size: Option<u64>,
    }
    let mut reader = xml::Reader::new(text);
    // What is listed: its address, its path as a place, whether it is a folder, its size.
    let mut found: Vec<(Url, String, bool, Option<u64>)> = Vec::new();
    let mut current: Option<Response> = None;
    // The element whose text is being read ("href", "getcontentlength").
    let mut reading: Option<&'static str> = None;
    let mut text_so_far = String::new();
    let mut seen_multistatus = false;
    let mut cut = false;
    while let Some(event) = reader.next_event() {
        let event = event.map_err(|_| NetError::BadResponse("the listing is not XML"))?;
        match event {
            Event::Start { name, .. } => match xml::local(&name) {
                "multistatus" => seen_multistatus = true,
                "response" => current = Some(Response::default()),
                "href" if current.is_some() => {
                    reading = Some("href");
                    text_so_far.clear();
                }
                "getcontentlength" if current.is_some() => {
                    reading = Some("getcontentlength");
                    text_so_far.clear();
                }
                "collection" => {
                    if let Some(response) = current.as_mut() {
                        response.folder = true;
                    }
                }
                _ => {}
            },
            Event::Text(piece) => {
                if reading.is_some() && text_so_far.len() < 8192 {
                    text_so_far.push_str(&piece);
                }
            }
            Event::End { name } => match (xml::local(&name), reading) {
                ("href", Some("href")) => {
                    if let Some(response) = current.as_mut() {
                        // The first one names the entry.
                        response
                            .href
                            .get_or_insert_with(|| text_so_far.trim().to_string());
                    }
                    reading = None;
                }
                ("getcontentlength", Some("getcontentlength")) => {
                    if let Some(response) = current.as_mut() {
                        response.size = text_so_far.trim().parse().ok();
                    }
                    reading = None;
                }
                ("response", _) => {
                    reading = None;
                    let Some(response) = current.take() else {
                        continue;
                    };
                    // (On the server that was asked, whatever the entry says: name,
                    // password and a trusted certificate go with what is listed.)
                    let Some(url) = response
                        .href
                        .and_then(|href| base.join(&path_of(&href)).ok())
                        .filter(|url| url.origin() == base.origin())
                    else {
                        continue;
                    };
                    // (The folder itself is one of them.)
                    if found.len() > MAX_ENTRIES {
                        cut = true;
                        break;
                    }
                    let path = decoded(trimmed(&url.path));
                    found.push((url, path, response.folder, response.size));
                }
                _ => {}
            },
        }
    }
    if !seen_multistatus {
        return Err(NetError::BadResponse(NOT_A_LISTING));
    }
    // The folder itself is among what is listed. (Letters may come in another case
    // than they were typed in, from a server whose disk does not tell them apart.)
    let begins = |path: &str, with: &str| {
        path.len() >= with.len()
            && path.is_char_boundary(with.len())
            && path[..with.len()].eq_ignore_ascii_case(with)
    };
    let asked = decoded(trimmed(&base.path));
    // (Named itself, or with something in it: the folder that was asked. A server
    // may leave the folder's own entry out; what it lists is in the folder still.)
    let is_asked = found.iter().any(|(_, path, ..)| {
        begins(path, &asked) && matches!(path.as_bytes().get(asked.len()), None | Some(b'/'))
    });
    // A server that names the folder otherwise: what is in the folder is told by
    // that name, the folder whose path all the others begin with.
    let named_otherwise = !is_asked;
    let own = if is_asked {
        asked
    } else {
        found
            .iter()
            .filter(|(_, _, folder, _)| *folder)
            .map(|(_, path, ..)| path)
            .min_by_key(|path| path.len())
            .filter(|own| found.iter().all(|(_, path, ..)| begins(path, own)))
            .cloned()
            .unwrap_or(asked)
    };
    let in_base = format!("{}/", trimmed(&base.path));
    let mut place = base.clone();
    let mut entries = Vec::new();
    for (url, path, folder, size) in found {
        if path.eq_ignore_ascii_case(&own) {
            // (The folder as its server writes it; its other name is no address.)
            if !named_otherwise {
                place = url;
            }
            continue;
        }
        // Directly in this folder.
        let Some(name) = begins(&path, &own)
            .then(|| &path[own.len()..])
            .and_then(|rest| rest.strip_prefix('/'))
            .filter(|name| !name.is_empty() && !name.contains('/'))
        else {
            continue;
        };
        if name.starts_with('.') || name.chars().any(char::is_control) {
            continue;
        }
        let url = if named_otherwise {
            // In the folder that answered, by the last step of the entry's name as
            // the server writes it (and nowhere but on that server).
            let step = trimmed(&url.path).rsplit('/').next().unwrap_or_default();
            match base.join(&format!("{in_base}{step}")) {
                Ok(url) if url.origin() == base.origin() => url,
                _ => continue,
            }
        } else {
            url
        };
        let mut address = url.to_string();
        if folder && !trimmed_ends_with_slash(&address) {
            address.push('/');
        }
        entries.push(Entry {
            name: capped(name, MAX_NAME_CHARS).to_string(),
            url: address,
            folder,
            size: size.filter(|_| !folder),
        });
    }
    let mut place = place.to_string();
    if !trimmed_ends_with_slash(&place) {
        place.push('/');
    }
    Ok(Listing {
        entries,
        place,
        cut,
    })
}

/// The path an entry is named by. A server may name its entries by whole addresses,
/// and one that stands behind another (which speaks TLS for it) writes its own name
/// and `http://` there, not what it is reached by: only the path is taken, on the
/// server that was asked. A space that was left as it is gets its escape.
fn path_of(href: &str) -> String {
    let href = href.trim();
    let after_server =
        |rest: &'_ str| -> String { rest.find('/').map_or("/", |at| &rest[at..]).to_string() };
    let path = match href.split_once("://") {
        Some((scheme, rest)) if scheme.bytes().all(|b| b.is_ascii_alphabetic()) => {
            after_server(rest)
        }
        // (`//host/path`: a server's name without the scheme, which is as little
        // taken from an entry as a whole address is.)
        _ => match href.strip_prefix("//") {
            Some(rest) => after_server(rest),
            None => href.to_string(),
        },
    };
    path.replace(' ', "%20")
}

fn trimmed_ends_with_slash(address: &str) -> bool {
    address.split('?').next().unwrap_or(address).ends_with('/')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse_web("https://nas.local:5006/music/My%20Albums/").unwrap()
    }

    fn listing(responses: &str) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
             <D:multistatus xmlns:D=\"DAV:\">{responses}</D:multistatus>"
        )
    }

    fn response(href: &str, folder: bool, size: Option<u64>) -> String {
        let kind = if folder {
            "<D:resourcetype><D:collection/></D:resourcetype>"
        } else {
            "<D:resourcetype/>"
        };
        let size = size.map_or(String::new(), |n| {
            format!("<D:getcontentlength>{n}</D:getcontentlength>")
        });
        format!(
            "<D:response><D:href>{href}</D:href><D:propstat><D:prop>{kind}{size}</D:prop>\
             <D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"
        )
    }

    #[test]
    fn a_listing_gives_what_is_in_the_folder() {
        let text = listing(
            &[
                response("/music/My%20Albums/", true, None),
                response("/music/My%20Albums/Abbey%20Road/", true, None),
                response(
                    "/music/My%20Albums/01%20%EB%B0%A4%ED%8E%B8%EC%A7%80.flac",
                    false,
                    Some(1234),
                ),
                // A whole address, as some servers write it.
                response(
                    "https://nas.local:5006/music/My%20Albums/b.mp3",
                    false,
                    Some(5),
                ),
                // A server behind another one (which speaks TLS for it) writes the
                // name and the scheme it knows itself by: the path is what counts.
                response(
                    "http://nas-inside:5005/music/My%20Albums/d.flac",
                    false,
                    Some(7),
                ),
                // A space left as it is, and the folder's own name in another case
                // (a server whose disk does not tell the cases apart).
                response("/music/my%20albums/e f.flac", false, Some(9)),
                // Left out: deeper, elsewhere, hidden, the parent.
                response("/music/My%20Albums/Abbey%20Road/01.flac", false, Some(1)),
                response("/other/x.flac", false, Some(1)),
                response("https://elsewhere.example/other/c.flac", false, Some(1)),
                response("/music/My%20Albums/.DS_Store", false, Some(1)),
                response("/music/", true, None),
            ]
            .concat(),
        );
        let entries = read_listing(&text, &base()).unwrap().entries;
        assert_eq!(
            entries,
            vec![
                Entry {
                    name: "Abbey Road".into(),
                    url: "https://nas.local:5006/music/My%20Albums/Abbey%20Road/".into(),
                    folder: true,
                    size: None,
                },
                Entry {
                    name: "01 밤편지.flac".into(),
                    url: "https://nas.local:5006/music/My%20Albums/01%20%EB%B0%A4%ED%8E%B8%EC%A7%80.flac"
                        .into(),
                    folder: false,
                    size: Some(1234),
                },
                Entry {
                    name: "b.mp3".into(),
                    url: "https://nas.local:5006/music/My%20Albums/b.mp3".into(),
                    folder: false,
                    size: Some(5),
                },
                // (Asked for on the server that was asked for the listing.)
                Entry {
                    name: "d.flac".into(),
                    url: "https://nas.local:5006/music/My%20Albums/d.flac".into(),
                    folder: false,
                    size: Some(7),
                },
                Entry {
                    name: "e f.flac".into(),
                    url: "https://nas.local:5006/music/my%20albums/e%20f.flac".into(),
                    folder: false,
                    size: Some(9),
                },
            ]
        );
        assert_eq!(path_of("http://inside/a b/c"), "/a%20b/c");
        assert_eq!(path_of("https://inside"), "/");
        assert_eq!(path_of("/a/b"), "/a/b");
        assert_eq!(path_of("b c"), "b%20c");
    }

    /// A server that was asked at one address and answered for another (it sent the
    /// request on) lists what is in the folder as it names it: that is what is
    /// shown, and the folder's own address is the server's.
    #[test]
    fn a_folder_that_the_server_names_otherwise_is_read_by_that_name() {
        let text = listing(
            &[
                response("/remote/dav/files/me/", true, None),
                response("/remote/dav/files/me/Albums/", true, None),
                response("/remote/dav/files/me/a.flac", false, Some(3)),
            ]
            .concat(),
        );
        // (Sent on: the answer comes from the address the server named, and is read
        // as that folder's.)
        let sent_on = Url::parse_web("https://nas.local:5006/remote/dav/files/me/").unwrap();
        let answered = answered_folder(base(), sent_on).unwrap();
        let found = read_listing(&text, &answered).unwrap();
        assert_eq!(found.place, "https://nas.local:5006/remote/dav/files/me/");
        let names: Vec<&str> = found.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["Albums", "a.flac"]);
        assert_eq!(
            found.entries[1].url,
            "https://nas.local:5006/remote/dav/files/me/a.flac"
        );
        // Asked and answered at the same address: that address, and an empty folder
        // is an empty folder.
        let empty = listing(&response("/music/My%20Albums/", true, None));
        let found = read_listing(&empty, &base()).unwrap();
        assert_eq!(found.place, "https://nas.local:5006/music/My%20Albums/");
        assert!(found.entries.is_empty());
        // A server that leaves the folder's own entry out: what it lists is in the
        // folder that was asked, also where that is a single folder.
        let child = listing(&response("/music/My%20Albums/Only/", true, None));
        let found = read_listing(&child, &base()).unwrap();
        assert_eq!(found.place, "https://nas.local:5006/music/My%20Albums/");
        assert_eq!(found.entries.len(), 1);
        assert_eq!(found.entries[0].name, "Only");
        // Entries that have no folder in common are not made into one.
        let apart = listing(
            &[
                response("/one/", true, None),
                response("/two/b.flac", false, Some(1)),
            ]
            .concat(),
        );
        let found = read_listing(&apart, &base()).unwrap();
        assert_eq!(found.place, "https://nas.local:5006/music/My%20Albums/");
        assert!(found.entries.is_empty());
    }

    /// A server that stands behind another one, which hands it the requests under
    /// `/webdav/` without that beginning, names what it lists as it knows it itself:
    /// from its own root. That is not where the folder is. The folder stays the one
    /// that was asked for (name and password go with what lies in the folder that is
    /// kept, and the root of the server in front is another matter), and what is in
    /// it is asked for there, by its name.
    #[test]
    fn a_folder_named_otherwise_without_being_sent_on_stays_the_one_asked_for() {
        let asked = Url::parse_web("https://nas.local:5006/webdav/").unwrap();
        let text = listing(
            &[
                response("/", true, None),
                response("/Albums/", true, None),
                response("/a%20b.flac", false, Some(3)),
                response("/Albums/deeper.flac", false, Some(1)),
                response("/.hidden", false, Some(1)),
            ]
            .concat(),
        );
        let found = read_listing(&text, &asked).unwrap();
        assert_eq!(found.place, "https://nas.local:5006/webdav/");
        assert_eq!(
            found.entries,
            vec![
                Entry {
                    name: "Albums".into(),
                    url: "https://nas.local:5006/webdav/Albums/".into(),
                    folder: true,
                    size: None,
                },
                Entry {
                    name: "a b.flac".into(),
                    url: "https://nas.local:5006/webdav/a%20b.flac".into(),
                    folder: false,
                    size: Some(3),
                },
            ]
        );
        // The same one folder down, where the server's name for the folder is not
        // its root: no address leaves the folder that was asked for.
        let asked = Url::parse_web("https://nas.local:5006/webdav/Albums/").unwrap();
        let text = listing(
            &[
                response("/Albums/", true, None),
                response("/Albums/One/", true, None),
                response("/Albums/01.flac", false, Some(2)),
            ]
            .concat(),
        );
        let found = read_listing(&text, &asked).unwrap();
        assert_eq!(found.place, "https://nas.local:5006/webdav/Albums/");
        let addresses: Vec<&str> = found.entries.iter().map(|e| e.url.as_str()).collect();
        assert_eq!(
            addresses,
            [
                "https://nas.local:5006/webdav/Albums/One/",
                "https://nas.local:5006/webdav/Albums/01.flac"
            ]
        );
    }

    /// Where a server sends a folder on to is the folder only on that same server,
    /// and never a folder that holds the one that was asked for: name and password
    /// are for the folder that was typed, not for what lies around it.
    #[test]
    fn a_folder_is_not_sent_on_to_one_that_holds_it_nor_to_another_server() {
        let at = |address: &str| {
            answered_folder(base(), Url::parse_web(address).unwrap()).map(|url| url.to_string())
        };
        let same = |address: &str| assert_eq!(at(address).unwrap(), address);
        same("https://nas.local:5006/music/My%20Albums/");
        same("https://nas.local:5006/remote/dav/files/me/");
        // The same folder written otherwise, a folder in it, one beside it.
        same("https://nas.local:5006/MUSIC/my%20albums");
        same("https://nas.local:5006/music/My%20Albums/One/");
        same("https://nas.local:5006/mus/");
        // The folder above, and the server's root.
        for wider in [
            "https://nas.local:5006/music/",
            "https://nas.local:5006/Music",
            "https://nas.local:5006/",
        ] {
            assert!(
                matches!(at(wider), Err(NetError::BadAddress)),
                "{wider}: {:?}",
                at(wider)
            );
        }
        // Another server (another port is one): the answer is read as the listing
        // of the folder that was asked.
        for elsewhere in [
            "https://elsewhere.example/music/",
            "https://nas.local/music/My%20Albums/",
        ] {
            assert_eq!(at(elsewhere).unwrap(), base().to_string());
        }
    }

    /// Other servers write the same answer with other prefixes, or with none.
    #[test]
    fn prefixes_do_not_matter() {
        let text = "<multistatus xmlns=\"DAV:\"><response><href>/music/My%20Albums/x.wv</href>\
                    <propstat><prop><lp1:resourcetype xmlns:lp1=\"DAV:\"/>\
                    <lp1:getcontentlength xmlns:lp1=\"DAV:\"> 77 </lp1:getcontentlength></prop>\
                    </propstat></response><d:response xmlns:d=\"DAV:\"><d:href>/music/My%20Albums/sub</d:href>\
                    <d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop>\
                    </d:propstat></d:response></multistatus>";
        let entries = read_listing(text, &base()).unwrap().entries;
        assert_eq!(entries.len(), 2);
        assert_eq!(
            (entries[0].name.as_str(), entries[0].size),
            ("x.wv", Some(77))
        );
        assert!(entries[1].folder);
        assert_eq!(
            entries[1].url,
            "https://nas.local:5006/music/My%20Albums/sub/"
        );
    }

    #[test]
    fn what_is_no_listing_is_an_error_and_damage_gives_fewer_entries() {
        assert!(read_listing("<html><body>Login</body></html>", &base()).is_err());
        assert!(read_listing("not xml <", &base()).is_err());
        assert!(read_listing("", &base()).is_err());
        // An entry without an address, a size that is no number.
        let text = listing(
            &[
                "<D:response><D:propstat/></D:response>".to_string(),
                "<D:response><D:href>/music/My%20Albums/a.flac</D:href><D:propstat><D:prop>\
             <D:getcontentlength>many</D:getcontentlength></D:prop></D:propstat></D:response>"
                    .to_string(),
            ]
            .concat(),
        );
        let entries = read_listing(&text, &base()).unwrap().entries;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].size, None);
    }

    /// A folder of more entries than are taken says that there are more; one of just
    /// as many (beside the folder itself, which the answer names too) does not.
    #[test]
    fn a_folder_longer_than_is_read_says_so() {
        let songs = |count: usize| {
            let mut all = response("/music/My%20Albums/", true, None);
            for n in 0..count {
                all += &response(&format!("/music/My%20Albums/{n}.flac"), false, None);
            }
            read_listing(&listing(&all), &base()).unwrap()
        };
        let whole = songs(MAX_ENTRIES);
        assert_eq!((whole.entries.len(), whole.cut), (MAX_ENTRIES, false));
        let longer = songs(MAX_ENTRIES + 1);
        assert_eq!((longer.entries.len(), longer.cut), (MAX_ENTRIES, true));
    }

    /// The disks of a NAS are asleep, and its first answer takes longer than is waited
    /// for: the folder is asked for once more, by when they turn.
    #[test]
    fn a_server_that_was_asleep_is_asked_once_more() {
        use std::io::{Read as _, Write as _};
        let server = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}/music/", server.local_addr().unwrap());
        let thread = std::thread::spawn(move || {
            let (asleep, _) = server.accept().unwrap();
            let (mut awake, _) = server.accept().unwrap();
            let mut asked = Vec::new();
            let mut piece = [0u8; 1024];
            while !asked.ends_with(QUESTION.as_bytes()) {
                let n = awake.read(&mut piece).unwrap();
                assert!(n > 0, "the whole question comes");
                asked.extend_from_slice(&piece[..n]);
            }
            let body = listing(&response("/music/a.flac", false, Some(5)));
            let head = "HTTP/1.1 207 Multi-Status\r\nConnection: close\r\nContent-Length: ";
            write!(awake, "{head}{}\r\n\r\n{body}", body.len()).unwrap();
            drop(asleep);
        });
        let limits = Limits {
            read: std::time::Duration::from_secs(2),
            ..Limits::new(MAX_LISTING_BYTES)
        };
        let found = listing_within(&url, &Access::default(), &limits);
        let found = found.expect("the second question is answered");
        assert_eq!(found.entries.len(), 1);
        assert_eq!(found.entries[0].name, "a.flac");
        thread.join().unwrap();
    }

    #[test]
    fn names_are_ordered_as_a_person_orders_them() {
        let mut names = vec![
            "10 b.flac",
            "2 a.flac",
            "1.flac",
            "B",
            "a10",
            "a9",
            "가",
            "A",
        ];
        names.sort_by_key(|name| natural_key(name));
        assert_eq!(
            names,
            [
                "1.flac",
                "2 a.flac",
                "10 b.flac",
                "A",
                "a9",
                "a10",
                "B",
                "가"
            ]
        );
        assert_eq!(decoded("a%20b%2Fc%zz%4"), "a b/c%zz%4");
    }
    /// An entry that names another server (`//host/path`, as a whole address does)
    /// is read as its path on the server that was asked: neither the folder's place
    /// nor a song's address leaves that server.
    #[test]
    fn an_entry_never_leads_to_another_server() {
        let text = listing(
            &[
                response("//elsewhere.example/music/My%20Albums/", true, None),
                response(
                    "//elsewhere.example/music/My%20Albums/a.flac",
                    false,
                    Some(7),
                ),
            ]
            .concat(),
        );
        let listing = read_listing(&text, &base()).unwrap();
        assert_eq!(listing.place, "https://nas.local:5006/music/My%20Albums/");
        assert_eq!(listing.entries.len(), 1);
        assert_eq!(
            listing.entries[0].url,
            "https://nas.local:5006/music/My%20Albums/a.flac"
        );
        assert_eq!(path_of("//elsewhere.example"), "/");
        assert_eq!(path_of("//elsewhere.example/a b"), "/a%20b");
    }
}
