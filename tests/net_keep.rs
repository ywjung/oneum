//! Albums of a network folder kept on the device: a share that runs here, in memory,
//! which can lose the connection in the middle of a file, give files only whole or
//! refuse some of them; a real folder on the disk; and a real library that takes in what
//! has come.
#[path = "library_support.rs"]
mod library_support;
mod net_support;

use library_support::{TestEnv, wait_scan, wait_until, write_tagged_wav};
use net_support::{HttpServer, Reply, Request, response};
use oneum::app::keep::{End, Keeper, Plan, Progress};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What the share holds and how it behaves.
#[derive(Default)]
struct Share {
    /// Every file by its path ("/dav/Album/01.wav").
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    /// Files and folders it does not hand out.
    closed: Mutex<BTreeSet<String>>,
    /// For a file: how much of each answer in turn comes before the connection is cut
    /// (the answers after those come whole).
    cuts: Mutex<HashMap<String, Vec<usize>>>,
    /// A file is only given whole.
    whole_only: AtomicBool,
    /// The sizes of files are not told in a listing.
    no_sizes: AtomicBool,
    /// Files asked for, each with the place it was asked from.
    asked: Mutex<Vec<(String, usize)>>,
    /// Files whose second half waits until the switch is set.
    held: Mutex<HashMap<String, Arc<AtomicBool>>>,
}

fn encoded(path: &str) -> String {
    path.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn decoded(path: &str) -> String {
    let bytes = path.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < bytes.len() {
        if bytes[i] == b'%' {
            out.push(u8::from_str_radix(&path[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

impl Share {
    fn put(&self, path: &str, bytes: impl Into<Vec<u8>>) {
        self.files
            .lock()
            .unwrap()
            .insert(path.to_string(), bytes.into());
    }

    fn asked(&self, path: &str) -> Vec<usize> {
        let asked = self.asked.lock().unwrap();
        let of = asked.iter().filter(|(file, _)| file == path);
        of.map(|(_, from)| *from).collect()
    }

    fn answer(&self, request: &Request) -> Reply {
        let path = decoded(&request.path);
        let named = path.trim_end_matches('/').to_string();
        if self.closed.lock().unwrap().contains(&named) {
            return Reply::Bytes(response(403, "Forbidden", &[], b""));
        }
        match request.method.as_str() {
            "PROPFIND" => Reply::Bytes(self.listing(&named)),
            "GET" => self.file(request, &named),
            _ => Reply::Bytes(response(405, "Not Allowed", &[], b"")),
        }
    }

    fn listing(&self, folder: &str) -> Vec<u8> {
        let below = format!("{folder}/");
        let files = self.files.lock().unwrap();
        let mut entries: BTreeMap<String, Option<usize>> = BTreeMap::new();
        for (path, bytes) in files.iter() {
            let Some(rest) = path.strip_prefix(&below) else {
                continue;
            };
            match rest.split_once('/') {
                Some((name, _)) => entries.insert(format!("{below}{name}/"), None),
                None => entries.insert(path.clone(), Some(bytes.len())),
            };
        }
        if entries.is_empty() {
            return response(404, "Not Found", &[], b"");
        }
        entries.insert(below, None);
        let mut body = String::from(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\">",
        );
        for (path, size) in entries {
            let kind = match size {
                None => "<D:resourcetype><D:collection/></D:resourcetype>".to_string(),
                Some(_) if self.no_sizes.load(Ordering::Relaxed) => "<D:resourcetype/>".to_string(),
                Some(size) => {
                    format!("<D:resourcetype/><D:getcontentlength>{size}</D:getcontentlength>")
                }
            };
            body.push_str(&format!(
                "<D:response><D:href>{}</D:href><D:propstat><D:prop>{kind}</D:prop>\
                 <D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
                encoded(&path)
            ));
        }
        body.push_str("</D:multistatus>");
        response(207, "Multi-Status", &[], body.as_bytes())
    }

    fn file(&self, request: &Request, path: &str) -> Reply {
        let files = self.files.lock().unwrap();
        let Some(bytes) = files.get(path) else {
            return Reply::Bytes(response(404, "Not Found", &[], b""));
        };
        let from = request
            .header("range")
            .and_then(|range| range.strip_prefix("bytes=")?.strip_suffix('-'))
            .and_then(|from| from.parse::<usize>().ok())
            .filter(|_| !self.whole_only.load(Ordering::Relaxed))
            .filter(|from| *from < bytes.len());
        self.asked
            .lock()
            .unwrap()
            .push((path.to_string(), from.unwrap_or(0)));
        let mut answer = match from {
            Some(from) => response(
                206,
                "Partial Content",
                &[(
                    "Content-Range",
                    &format!("bytes {from}-{}/{}", bytes.len() - 1, bytes.len()),
                )],
                &bytes[from..],
            ),
            None => response(200, "OK", &[], bytes),
        };
        let head = answer.len() - (bytes.len() - from.unwrap_or(0));
        if let Some(cuts) = self.cuts.lock().unwrap().get_mut(path)
            && !cuts.is_empty()
        {
            answer.truncate(head + cuts.remove(0));
        }
        if let Some(open) = self.held.lock().unwrap().get(path) {
            let rest = answer.split_off(head + (answer.len() - head) / 2);
            return Reply::Held {
                first: answer,
                rest,
                open: open.clone(),
            };
        }
        Reply::Bytes(answer)
    }
}

/// The share, the folder music is kept in, and what keeps it there.
struct Desk {
    share: Arc<Share>,
    server: HttpServer,
    keeper: Keeper,
    env: TestEnv,
}

impl Desk {
    fn new() -> Desk {
        let share = Arc::new(Share::default());
        let answers = share.clone();
        let server = HttpServer::start(move |request| answers.answer(request));
        let env = TestEnv::new();
        let mut keeper = Keeper::new(&env.dir.path().join("Network Music"));
        // (A test does not wait as long as a listener would.)
        keeper.waits = vec![Duration::from_millis(5); 4];
        Desk {
            share,
            server,
            keeper,
            env,
        }
    }

    fn url(&self, path: &str) -> String {
        self.server.url(&encoded(path))
    }

    fn plan(&self, path: &str) -> Plan {
        self.keeper
            .plan(&self.url(path), || true)
            .expect("the folder is read")
            .expect("nobody stopped it")
    }

    /// Fetches what is planned, and tells what came.
    fn fetch(&self, plan: &Plan) -> (End, usize, usize, Vec<PathBuf>) {
        let mut came = Vec::new();
        let outcome = self.keeper.fetch(plan, &Progress::default(), |files| {
            came.extend_from_slice(files);
        });
        (outcome.end, outcome.songs, outcome.missed, came)
    }

    fn kept(&self, path: &str) -> PathBuf {
        self.keeper.place(&self.url(path)).expect("a place")
    }
}

/// Every file under a folder, hidden ones too, by its path in it.
fn files_under(folder: &Path) -> Vec<String> {
    fn walk(folder: &Path, top: &Path, found: &mut Vec<String>) {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, top, found);
            } else {
                let inside = path.strip_prefix(top).unwrap();
                found.push(inside.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut found = Vec::new();
    walk(folder, folder, &mut found);
    found.sort();
    found
}

fn song(env: &TestEnv, title: &str, millis: u32) -> Vec<u8> {
    let file = env.dir.path().join("song.wav");
    write_tagged_wav(&file, millis, title, "가수", "앨범");
    std::fs::read(&file).unwrap()
}

/// An album of two discs with its cover, its lyrics and a text beside them.
fn album(desk: &Desk) {
    let at = "/dav/가수/앨범: 첫";
    for (path, title) in [
        ("CD1/01 하나.wav", "하나"),
        ("CD1/02 둘.wav", "둘"),
        ("CD2/01 셋.wav", "셋"),
    ] {
        let millis = 300 + 100 * title.len() as u32;
        let bytes = song(&desk.env, title, millis);
        desk.share.put(&format!("{at}/{path}"), bytes);
    }
    desk.share
        .put(&format!("{at}/CD1/01 하나.lrc"), "[00:00.10]가사");
    desk.share.put(&format!("{at}/CD1/notes.txt"), "not lyrics");
    desk.share.put(&format!("{at}/CD1/booklet.pdf"), "pages");
    desk.share.put(&format!("{at}/cover.jpg"), "a picture");
    desk.share.put(&format!("{at}/back.jpg"), "another");
    desk.share
        .put(&format!("{at}/@eaDir/01 하나.wav/x.wav"), "a thumbnail");
}

/// An album comes whole: its songs of all discs, its cover and its lyrics, and nothing
/// else that lies there. The library has its songs, and what is there is not fetched a
/// second time.
#[test]
fn an_album_is_kept_and_its_songs_are_in_the_library() {
    let desk = Desk::new();
    album(&desk);
    let plan = desk.plan("/dav/가수/앨범: 첫/");
    assert_eq!((plan.songs, plan.songs_here), (3, 0));
    assert_eq!(plan.files.len(), 5, "the cover and the words too");
    let bytes: usize = {
        let files = desk.share.files.lock().unwrap();
        let wanted = files.iter().filter(|(path, _)| {
            !path.contains("@eaDir")
                && (path.ends_with(".wav") || path.ends_with(".lrc") || path.ends_with("cover.jpg"))
        });
        wanted.map(|(_, bytes)| bytes.len()).sum()
    };
    assert_eq!(plan.bytes, bytes as u64);

    let library = desk.env.open();
    let progress = Progress::default();
    let outcome = desk.keeper.fetch(&plan, &progress, |files| {
        // (The folder is a music folder from the first file on.)
        let _ = library.add_folder(desk.keeper.root());
        library.files_came(files);
    });
    assert_eq!(
        (outcome.end, outcome.songs, outcome.missed),
        (End::Done, 3, 0)
    );
    assert_eq!(progress.songs.load(Ordering::Relaxed), 3);
    assert_eq!(progress.bytes.load(Ordering::Relaxed), plan.bytes);
    let files = files_under(desk.keeper.root());
    assert_eq!(files.len(), 5, "{files:?}");
    for (path, bytes) in desk.share.files.lock().unwrap().iter() {
        let here = desk.kept(path);
        let wanted = plan.files.iter().any(|f| here.ends_with(&f.to));
        assert_eq!(std::fs::read(&here).ok().as_ref() == Some(bytes), wanted);
    }
    wait_scan(&library);
    let mut titles: Vec<String> = library
        .snapshot()
        .tracks
        .iter()
        .map(|t| t.title.clone())
        .collect();
    titles.sort();
    assert_eq!(titles, ["둘", "셋", "하나"]);

    // Again: all of it is there.
    let again = desk.plan("/dav/가수/앨범: 첫/");
    assert_eq!((again.songs, again.songs_here), (3, 3));
    assert!(again.files.is_empty() && again.bytes == 0);
    // A song that is another one now is fetched again.
    let other = song(&desk.env, "하나", 2000);
    desk.share
        .put("/dav/가수/앨범: 첫/CD1/01 하나.wav", other.clone());
    let changed = desk.plan("/dav/가수/앨범: 첫/");
    assert_eq!((changed.files.len(), changed.songs_here), (1, 2));
    assert_eq!(desk.fetch(&changed).0, End::Done);
    let here = desk.kept("/dav/가수/앨범: 첫/CD1/01 하나.wav");
    assert_eq!(std::fs::read(here).unwrap(), other);
}

/// The connection is lost again and again: what has come is not asked for a second
/// time, and the song is whole in the end.
#[test]
fn a_song_goes_on_where_the_connection_was_lost() {
    let desk = Desk::new();
    let bytes = library_support::noise(1_000_000, 7);
    let path = "/dav/long.flac";
    desk.share.put(path, bytes.clone());
    // (Every other answer is lost at once: the reading itself asks a second time, and
    // only then is it taken up anew.)
    let cuts = vec![400_000, 0, 70_000, 300_000, 0, 0];
    desk.share
        .cuts
        .lock()
        .unwrap()
        .insert(path.to_string(), cuts);
    let plan = desk.plan("/dav/");
    let progress = Progress::default();
    let outcome = desk.keeper.fetch(&plan, &progress, |_| {});
    assert_eq!((outcome.end, outcome.songs), (End::Done, 1));
    assert!(std::fs::read(desk.kept(path)).unwrap() == bytes);
    assert_eq!(progress.bytes.load(Ordering::Relaxed), 1_000_000);
    let asked = desk.share.asked(path);
    assert_eq!(
        asked,
        [0, 400_000, 0, 400_000, 700_000, 0, 700_000],
        "it goes on from where it was"
    );
}

/// A server that gives files only from their start, and loses the connection: it is
/// begun anew, and where it never gets through the job ends with nothing half there.
#[test]
fn a_server_that_gives_only_whole_files_is_asked_from_the_start() {
    let desk = Desk::new();
    let bytes = library_support::noise(200_000, 3);
    desk.share.whole_only.store(true, Ordering::Relaxed);
    desk.share.put("/dav/a.flac", bytes.clone());
    let cut = |times: usize| {
        let cuts = vec![90_000; times];
        let mut all = desk.share.cuts.lock().unwrap();
        all.insert("/dav/a.flac".to_string(), cuts);
    };
    cut(2);
    let plan = desk.plan("/dav/");
    let progress = Progress::default();
    let outcome = desk.keeper.fetch(&plan, &progress, |_| {});
    assert_eq!((outcome.end, outcome.songs), (End::Done, 1));
    assert!(std::fs::read(desk.kept("/dav/a.flac")).unwrap() == bytes);
    assert_eq!(
        progress.bytes.load(Ordering::Relaxed),
        200_000,
        "what was thrown away is not counted"
    );

    // One that never gets further than that.
    desk.share.put("/dav/b.flac", bytes);
    let cuts = vec![90_000; 1000];
    let mut all = desk.share.cuts.lock().unwrap();
    all.insert("/dav/b.flac".to_string(), cuts);
    drop(all);
    let (end, songs, _, came) = desk.fetch(&desk.plan("/dav/"));
    assert_eq!((end, songs, came.len()), (End::Lost, 0, 0));
    assert_eq!(
        files_under(desk.keeper.root()).len(),
        1,
        "nothing half there"
    );
}

/// Stopped in the middle of a song: it ends at once, what was whole stays, and
/// nothing half is left. Begun again, only the rest is fetched.
#[test]
fn stopped_in_the_middle_it_keeps_what_is_whole() {
    let desk = Desk::new();
    let bytes = library_support::noise(100_000, 5);
    for name in ["1", "2", "3"] {
        desk.share.put(&format!("/dav/{name}.flac"), bytes.clone());
    }
    let open = Arc::new(AtomicBool::new(false));
    let mut held = desk.share.held.lock().unwrap();
    held.insert("/dav/2.flac".to_string(), open.clone());
    drop(held);
    let plan = desk.plan("/dav/");
    let progress = Progress::default();
    let mut came = Vec::new();
    let end = std::thread::scope(|scope| {
        let job = scope.spawn(|| {
            desk.keeper
                .fetch(&plan, &progress, |files| came.extend_from_slice(files))
        });
        wait_until("half of the second song", Duration::from_secs(10), || {
            progress.bytes.load(Ordering::Relaxed) >= 150_000
        });
        progress.stop();
        let asked_to = Instant::now();
        // (The server says nothing more: the read ends by itself when it is let go.)
        open.store(true, Ordering::Release);
        let outcome = job.join().unwrap();
        assert!(asked_to.elapsed() < Duration::from_secs(5));
        outcome.end
    });
    assert_eq!(end, End::Stopped);
    assert_eq!(came, [desk.kept("/dav/1.flac")]);
    assert_eq!(files_under(desk.keeper.root()).len(), 1);
    let rest = desk.plan("/dav/");
    assert_eq!((rest.files.len(), rest.songs_here), (2, 1));
    // Stopped while the folders are still being read.
    let stopped = desk.keeper.plan(&desk.url("/dav/"), || false);
    assert!(matches!(stopped, Ok(None)));
}

/// What the server does not hand out is passed by and counted; the others come.
#[test]
fn what_the_server_refuses_does_not_hold_up_the_others() {
    let desk = Desk::new();
    for path in [
        "/dav/a/1.flac",
        "/dav/a/2.flac",
        "/dav/b/1.flac",
        "/dav/c/1.flac",
    ] {
        desk.share.put(path, path.as_bytes());
    }
    let mut closed = desk.share.closed.lock().unwrap();
    closed.insert("/dav/a/1.flac".to_string());
    closed.insert("/dav/b".to_string());
    drop(closed);
    let plan = desk.plan("/dav/");
    assert_eq!((plan.songs, plan.unread), (3, 1));
    let (end, songs, missed, came) = desk.fetch(&plan);
    assert_eq!((end, songs, missed, came.len()), (End::Done, 2, 1, 2));
    // The folder itself refused: that is said, not taken for an empty one.
    assert!(desk.keeper.plan(&desk.url("/dav/b/"), || true).is_err());
}

/// Where the sizes are not told, what is there counts as there, and a song that is cut
/// off by the server is not taken for whole.
#[test]
fn sizes_that_are_not_told() {
    let desk = Desk::new();
    desk.share.no_sizes.store(true, Ordering::Relaxed);
    desk.share
        .put("/dav/1.flac", library_support::noise(9000, 1));
    let plan = desk.plan("/dav/");
    assert!(plan.unsized_files && plan.bytes == 0 && plan.files.len() == 1);
    assert_eq!(desk.fetch(&plan).0, End::Done);
    assert!(desk.plan("/dav/").files.is_empty());
    assert!(desk.keeper.holds(&desk.url("/dav/1.flac"), None));
    assert!(!desk.keeper.holds(&desk.url("/dav/1.flac"), Some(8999)));
}

/// A device without room is told before it is full to the last byte.
#[test]
fn a_full_device_ends_it_before_it_is_full() {
    let mut desk = Desk::new();
    desk.share.put("/dav/1.flac", vec![1u8; 50_000]);
    desk.keeper.space = |_| Some(oneum::app::keep::SPARE_BYTES + 49_999);
    let plan = desk.plan("/dav/");
    assert_eq!(desk.fetch(&plan).0, End::Full);
    assert!(files_under(desk.keeper.root()).is_empty());
    desk.keeper.space = |_| Some(oneum::app::keep::SPARE_BYTES + 50_000);
    assert_eq!(desk.fetch(&plan).0, End::Done);
}

/// Deleted from the device: the songs with what came beside them and the folders that
/// are empty then, but no file the app did not bring. Songs the listener did nothing
/// with leave the library; one with a heart stays, and is itself again when the album is
/// kept once more.
#[test]
fn an_album_that_is_deleted_from_the_device_can_come_again() {
    let desk = Desk::new();
    album(&desk);
    let library = desk.env.open();
    let keep = || {
        let plan = desk.plan("/dav/가수/");
        let outcome = desk.keeper.fetch(&plan, &Progress::default(), |files| {
            let _ = library.add_folder(desk.keeper.root());
            library.files_came(files);
        });
        assert_eq!(outcome.end, End::Done);
        wait_scan(&library);
    };
    keep();
    let id_of = |title: &str| {
        let snapshot = library.snapshot();
        let found = snapshot.tracks.iter().find(|t| t.title == title);
        found.map(|t| (t.id, t.available))
    };
    let (loved, _) = id_of("하나").expect("the song");
    library.set_favorite(&[loved], true).unwrap();
    let own = desk.kept("/dav/가수/앨범: 첫/CD2/my own.pdf");
    std::fs::write(&own, "the listener's").unwrap();

    let gone = desk.keeper.remove(&desk.kept("/dav/가수/앨범: 첫"));
    assert_eq!(gone.len(), 5, "{gone:?}");
    library.files_went(&gone);
    let left = files_under(desk.keeper.root());
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(own.is_file());
    assert_eq!(id_of("둘"), None);
    assert_eq!(id_of("하나"), Some((loved, false)));
    assert_eq!(library.missing_tracks().len(), 1);

    keep();
    assert_eq!(id_of("하나"), Some((loved, true)));
    assert_eq!(library.snapshot().tracks.len(), 3);
    assert!(library.missing_tracks().is_empty());

    // Taken out of the library by hand, with their files: they come again too.
    let ids: Vec<_> = library.snapshot().tracks.iter().map(|t| t.id).collect();
    let files: Vec<PathBuf> = {
        let snapshot = library.snapshot();
        snapshot.tracks.iter().map(|t| t.path.clone()).collect()
    };
    library.remove_tracks(&ids).unwrap();
    desk.keeper.remove_files(&files);
    assert_eq!(files_under(desk.keeper.root()).len(), 1);
    keep();
    assert_eq!(library.snapshot().tracks.len(), 3);
}

/// Nothing outside the folder is ever deleted, whatever is asked for.
#[test]
fn only_what_is_kept_is_deleted() {
    let desk = Desk::new();
    desk.share.put("/dav/1.flac", "music");
    assert_eq!(desk.fetch(&desk.plan("/dav/")).0, End::Done);
    let outside = desk.env.music().join("mine.flac");
    std::fs::write(&outside, "mine").unwrap();
    let round = desk.keeper.root().join("../music/mine.flac");
    desk.keeper.remove_files(&[outside.clone(), round]);
    assert!(desk.keeper.remove(&desk.env.music()).is_empty());
    assert!(outside.is_file());
    // All of it: the folder itself stays (it is a music folder of the library).
    assert_eq!(desk.keeper.remove(desk.keeper.root()).len(), 1);
    assert!(desk.keeper.root().is_dir());
    assert!(files_under(desk.keeper.root()).is_empty());
}

/// Deleted while it is being fetched: what was on its way does not come back, and the
/// library is not told of what is gone.
#[test]
fn what_is_deleted_while_it_is_fetched_does_not_come_back() {
    let desk = Desk::new();
    let bytes = library_support::noise(100_000, 5);
    for name in ["1", "2", "3"] {
        desk.share
            .put(&format!("/dav/a/{name}.flac"), bytes.clone());
    }
    let open = Arc::new(AtomicBool::new(false));
    let mut held = desk.share.held.lock().unwrap();
    held.insert("/dav/a/2.flac".to_string(), open.clone());
    drop(held);
    let plan = desk.plan("/dav/a/");
    let progress = Progress::default();
    let mut came = Vec::new();
    std::thread::scope(|scope| {
        let job = scope.spawn(|| {
            desk.keeper
                .fetch(&plan, &progress, |files| came.extend_from_slice(files))
        });
        wait_until("half of the second song", Duration::from_secs(10), || {
            progress.bytes.load(Ordering::Relaxed) >= 150_000
        });
        progress.stop();
        let still = desk.keeper.hold();
        assert_eq!(desk.keeper.remove(&desk.kept("/dav/a/")).len(), 1);
        // (The rest of the second song is there now, and waits at the door.)
        open.store(true, Ordering::Release);
        std::thread::sleep(Duration::from_millis(100));
        drop(still);
        assert_eq!(job.join().unwrap().end, End::Stopped);
    });
    assert_eq!(came, [] as [PathBuf; 0]);
    assert!(files_under(desk.keeper.root()).is_empty());
}

/// What an app that was ended in the middle left is gone the next time it starts, and
/// nothing else is.
#[test]
fn what_was_half_fetched_is_tidied_away() {
    let desk = Desk::new();
    desk.keeper.tidy();
    desk.share.put("/dav/1.flac", "music");
    assert_eq!(desk.fetch(&desk.plan("/dav/")).0, End::Done);
    let half = desk.keeper.root().join(".partial");
    std::fs::create_dir(&half).unwrap();
    std::fs::write(half.join("file"), "mus").unwrap();
    desk.keeper.tidy();
    assert!(!half.exists());
    assert!(desk.kept("/dav/1.flac").is_file());
}

/// An album that came with the folder above it meanwhile is not fetched again.
#[test]
fn what_came_meanwhile_is_not_fetched_again() {
    let desk = Desk::new();
    desk.share.put("/dav/a/1.flac", "music");
    desk.share.put("/dav/2.flac", "more music");
    let all = desk.plan("/dav/");
    assert_eq!(desk.fetch(&desk.plan("/dav/a/")).0, End::Done);
    let progress = Progress::default();
    let outcome = desk.keeper.fetch(&all, &progress, |_| {});
    assert_eq!((outcome.end, outcome.songs), (End::Done, 2));
    assert_eq!(progress.bytes.load(Ordering::Relaxed), all.bytes);
    assert_eq!(desk.share.asked("/dav/a/1.flac").len(), 1);
}

/// Songs that have left the library take their files along: the file of a sheet and the
/// sheet itself only with the last song of it, and what was fetched beside the songs
/// with the last one of the album.
#[test]
fn files_go_with_the_songs_that_leave_the_library() {
    let desk = Desk::new();
    let long = song(&desk.env, "긴 것", 2_000);
    desk.share.put("/dav/앨범/disc.wav", long);
    let sheet = "FILE \"disc.wav\" WAVE\n\
                 TRACK 01 AUDIO\nTITLE \"하나\"\nINDEX 01 00:00:00\n\
                 TRACK 02 AUDIO\nTITLE \"둘\"\nINDEX 01 00:01:00\n";
    desk.share.put("/dav/앨범/disc.cue", sheet);
    desk.share.put("/dav/앨범/cover.jpg", "a picture");
    desk.share
        .put("/dav/앨범/덤/bonus.wav", song(&desk.env, "덤", 400));
    let library = desk.env.open();
    desk.keeper
        .fetch(&desk.plan("/dav/"), &Progress::default(), |files| {
            let _ = library.add_folder(desk.keeper.root());
            library.files_came(files);
        });
    wait_until("three songs", Duration::from_secs(20), || {
        library.snapshot().tracks.len() == 3
    });
    let leave = |title: &str| {
        let snapshot = library.snapshot();
        let found = snapshot.tracks.iter().find(|track| track.title == title);
        let track = found.expect(title).clone();
        library.remove_tracks(&[track.id]).unwrap();
        let snapshot = library.snapshot();
        let files = desk
            .keeper
            .files_of(std::slice::from_ref(&track.path), |sheet| {
                let mut tracks = snapshot.tracks.iter();
                tracks.any(|track| oneum::library::cue::sheet_of(&track.path) == Some(sheet))
            });
        desk.keeper.remove_files(&files);
        files_under(&desk.kept("/dav/앨범/"))
    };
    let all = ["cover.jpg", "disc.cue", "disc.wav", "덤/bonus.wav"];
    assert_eq!(leave("하나"), all, "another song is played from the file");
    assert_eq!(leave("둘"), ["cover.jpg", "덤/bonus.wav"]);
    assert_eq!(leave("덤"), [] as [&str; 0]);
    assert!(!desk.kept("/dav/앨범/").exists());
}
