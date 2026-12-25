//! Lyrics from the internet against a lyrics service that runs here: what the app
//! asks, how often, what it makes of the answers, and that a song the file of which
//! has its own synced lyrics is not asked for at all. The stand-in reads the requests
//! with code of its own, not with the app's.
mod net_support;

use net_support::{HttpServer, Reply, Request, response};
use oneum::library::details::{self, Details};
use oneum::library::lyrics::Lyrics;
use oneum::library::online_lyrics::Source;
use oneum::net::lyrics::Song;
use std::sync::{Arc, Mutex};

const SYNCED: &str = "[00:01.00] 첫 줄\n[00:03.50] 둘째 줄\n[00:06.00] third line";
const PLAIN: &str = "첫 줄\n둘째 줄\nthird line";

/// A value of a query as it was meant: `%XX` back to bytes.
fn unescaped(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).expect("hex");
            out.push(u8::from_str_radix(hex, 16).expect("hex digits"));
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).expect("utf-8")
}

/// The names and values of a request's query.
fn query(request: &Request) -> Vec<(String, String)> {
    let (_, query) = request.path.split_once('?').unwrap_or((&request.path, ""));
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (name.to_string(), unescaped(value))
        })
        .collect()
}

fn value<'a>(query: &'a [(String, String)], name: &str) -> &'a str {
    query
        .iter()
        .find(|(key, _)| key == name)
        .map_or("", |(_, value)| value.as_str())
}

/// A lyrics service that knows "밤편지" by 아이유 (with times), "Words Only" (without)
/// and "Humming" (no words at all), and keeps every request it gets.
fn service() -> (HttpServer, Arc<Mutex<Vec<Request>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let server = {
        let seen = seen.clone();
        HttpServer::start(move |request| {
            seen.lock().unwrap().push(request.clone());
            if request.method != "GET" || !request.path.starts_with("/api/get?") {
                return Reply::Bytes(response(400, "Bad Request", &[], b""));
            }
            let query = query(request);
            // As the real service: a length of more than an hour is refused, and a
            // song is found under an album only if the album is the one it has.
            let seconds = value(&query, "duration").parse::<u64>().unwrap_or(1);
            if !(1..=3600).contains(&seconds) {
                return Reply::Bytes(response(400, "Bad Request", &[], b"duration"));
            }
            let album = query.iter().find(|(key, _)| key == "album_name");
            if album.is_some_and(|(_, album)| album != "Palette") {
                let body = br#"{"statusCode":404,"name":"TrackNotFound","message":"none"}"#;
                return Reply::Bytes(response(404, "Not Found", &[], body));
            }
            let body = match (value(&query, "track_name"), value(&query, "artist_name")) {
                ("밤편지", "아이유 (IU)") => serde_json::json!({
                    "id": 7, "trackName": "밤편지", "artistName": "아이유 (IU)",
                    "instrumental": false, "plainLyrics": PLAIN, "syncedLyrics": SYNCED,
                }),
                ("Words Only", _) => serde_json::json!({
                    "id": 8, "instrumental": false, "plainLyrics": PLAIN, "syncedLyrics": null,
                }),
                ("Humming", _) => serde_json::json!({
                    "id": 9, "instrumental": true, "plainLyrics": null, "syncedLyrics": null,
                }),
                ("Garbage", _) => {
                    return Reply::Bytes(response(200, "OK", &[], b"<html>not the service</html>"));
                }
                ("Endless", _) => {
                    let body = vec![b' '; (1 << 20) + 1];
                    return Reply::Bytes(response(200, "OK", &[], &body));
                }
                _ => {
                    let body = br#"{"code":404,"name":"TrackNotFound","message":"none"}"#;
                    return Reply::Bytes(response(404, "Not Found", &[], body));
                }
            };
            let json = [("Content-Type", "application/json")];
            Reply::Bytes(response(200, "OK", &json, body.to_string().as_bytes()))
        })
    };
    (server, seen)
}

fn night_letter() -> Song<'static> {
    Song {
        title: "밤편지",
        artist: "아이유 (IU)",
        album: "Palette",
        duration_ms: 253_400,
    }
}

fn song(title: &'static str) -> Song<'static> {
    Song {
        title,
        artist: "Somebody",
        album: "",
        duration_ms: 0,
    }
}

#[test]
fn a_song_is_asked_for_once_by_its_title_artist_album_and_length_and_nothing_else() {
    let (mut server, seen) = service();
    let cache = tempfile::tempdir().unwrap();
    let source = Source::new(cache.path(), &server.url(""));
    let lyrics = source
        .find(&night_letter())
        .expect("the service knows the song");
    let lines = lyrics.timed.as_ref().expect("with times");
    assert_eq!(lines.len(), 3);
    assert_eq!((lines[1].at_ms, lines[1].text.as_str()), (3_500, "둘째 줄"));
    assert_eq!(lyrics.plain, PLAIN);

    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let request = &seen[0];
        assert_eq!(
            query(request),
            [
                ("track_name".to_string(), "밤편지".to_string()),
                ("artist_name".to_string(), "아이유 (IU)".to_string()),
                ("album_name".to_string(), "Palette".to_string()),
                ("duration".to_string(), "253".to_string()),
            ]
        );
        // The request says who asks only as far as "the app": no account, nothing
        // that tells one listener from another, nothing about the device.
        let mut names: Vec<&str> = request.headers.iter().map(|(n, _)| n.as_str()).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            ["accept-encoding", "connection", "host", "user-agent"]
        );
        // (The app's name and version, as the service asks of its clients.)
        let agent = request.header("user-agent").expect("a user agent");
        assert_eq!(agent, format!("OnEum/{}", env!("CARGO_PKG_VERSION")));
        assert!(request.body.is_empty());
    }

    // What came back is kept: the same song is not asked for again, by this source or
    // by one that starts later (the app after a restart).
    assert_eq!(source.find(&night_letter()), Some(lyrics.clone()));
    let later = Source::new(cache.path(), &server.url(""));
    assert_eq!(later.find(&night_letter()), Some(lyrics));
    assert_eq!(seen.lock().unwrap().len(), 1);
    // Nothing that is kept is named after the song.
    for entry in std::fs::read_dir(cache.path().join("lyrics")).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(name.is_ascii() && !name.contains("IU"), "{name}");
    }
    server.stop();
}

#[test]
fn what_the_service_does_not_have_is_remembered_and_what_it_cannot_say_is_not() {
    let (mut server, seen) = service();
    let cache = tempfile::tempdir().unwrap();
    let source = Source::new(cache.path(), &server.url("/"));
    let asked = || seen.lock().unwrap().len();

    // A song it does not know, and one without words: asked once each.
    assert_eq!(source.find(&song("Nobody Knows This")), None);
    assert_eq!(source.find(&song("Nobody Knows This")), None);
    assert_eq!(asked(), 1);
    assert_eq!(source.find(&song("Humming")), None);
    assert_eq!(source.find(&song("Humming")), None);
    assert_eq!(asked(), 2);
    // Words without times are words all the same.
    let words = source.find(&song("Words Only")).expect("plain lyrics");
    assert!(words.timed.is_none());
    assert_eq!(words.plain, PLAIN);
    assert_eq!(asked(), 3);
    // A song without an artist, or without a title, is not asked for.
    let unnamed = Song {
        artist: "  ",
        ..song("Untitled")
    };
    assert_eq!(source.find(&unnamed), None);
    assert_eq!(source.find(&song("")), None);
    assert_eq!(asked(), 3);

    // An answer that is not the service's is no lyrics, nothing is kept of it, and
    // the service is left alone for a while after it: the next song is not asked for.
    assert_eq!(source.find(&song("Garbage")), None);
    assert_eq!(asked(), 4);
    assert_eq!(source.find(&song("Another One")), None);
    assert_eq!(asked(), 4);
    // (What is kept still answers meanwhile.)
    assert!(source.find(&song("Words Only")).is_some());
    // An answer without an end is not read to its end.
    let fresh = Source::new(cache.path(), &server.url(""));
    assert_eq!(fresh.find(&song("Endless")), None);
    assert_eq!(asked(), 5);
    // Neither of the two was kept: a source that starts later asks again.
    let later = Source::new(cache.path(), &server.url(""));
    assert_eq!(later.find(&song("Garbage")), None);
    assert_eq!(asked(), 6);
    server.stop();
}

#[test]
fn a_file_with_synced_lyrics_of_its_own_is_not_asked_for() {
    let (mut server, seen) = service();
    let cache = tempfile::tempdir().unwrap();
    let source = Source::new(cache.path(), &server.url(""));
    let asked = || seen.lock().unwrap().len();
    let of_the_file = |text: &str| Details {
        lyrics: Lyrics::from_text(text),
        ..Details::default()
    };

    // The file's own lyrics follow the song: they stay, and nothing is asked.
    let own = of_the_file("[00:02.00] the file's own line\n[00:04.00] and its second");
    assert!(!own.wants_online_lyrics());
    let kept = details::with_online_lyrics(own.clone(), &source, &night_letter());
    assert_eq!(kept, own);
    assert!(!kept.lyrics_online);
    assert_eq!(asked(), 0);

    // The file has words without times and the service has them with times: those
    // of the service are shown, and said to be from there.
    let plain = of_the_file("the file's words\nwithout times");
    assert!(plain.wants_online_lyrics());
    let found = details::with_online_lyrics(plain.clone(), &source, &night_letter());
    assert!(found.lyrics_online);
    assert_eq!(
        found
            .lyrics
            .as_ref()
            .and_then(|l| l.timed.as_ref())
            .map(Vec::len),
        Some(3)
    );
    assert_eq!(asked(), 1);

    // The service has only words too: the file's own stay.
    let same = details::with_online_lyrics(plain.clone(), &source, &song("Words Only"));
    assert_eq!(same, plain);
    assert_eq!(asked(), 2);

    // The file has nothing: whatever the service has is shown; a song it does not
    // know stays without lyrics.
    let none = Details::default();
    let words = details::with_online_lyrics(none.clone(), &source, &song("Words Only"));
    assert!(words.lyrics_online && words.lyrics.is_some());
    let unknown = details::with_online_lyrics(none.clone(), &source, &song("Unknown"));
    assert_eq!(unknown, none);
    assert_eq!(asked(), 3);
    server.stop();
}

#[test]
fn a_service_that_is_not_there_costs_one_try_and_no_lyrics() {
    // A port nothing listens on.
    let port = {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.local_addr().unwrap().port()
    };
    let cache = tempfile::tempdir().unwrap();
    let source = Source::new(cache.path(), &format!("http://127.0.0.1:{port}"));
    let started = std::time::Instant::now();
    assert_eq!(source.find(&night_letter()), None);
    assert_eq!(source.find(&song("Words Only")), None);
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    // Nothing was kept: the songs are asked for again when the service is back.
    assert!(
        !cache.path().join("lyrics").exists()
            || std::fs::read_dir(cache.path().join("lyrics"))
                .unwrap()
                .next()
                .is_none()
    );
    // An address that is none is no lyrics either.
    let nowhere = Source::new(cache.path(), "ftp://lyrics.example");
    assert_eq!(nowhere.find(&night_letter()), None);
}

/// The service finds a song under an album only as it spells the album, and takes no
/// length of more than an hour: a song whose album is written otherwise is found
/// without it, and a long one is asked for without its length.
#[test]
fn another_spelling_of_the_album_and_a_very_long_song_are_found_all_the_same() {
    let (mut server, seen) = service();
    let cache = tempfile::tempdir().unwrap();
    let source = Source::new(cache.path(), &server.url(""));
    let asked = || seen.lock().unwrap().len();
    let other_album = Song {
        album: "Palette (Deluxe Edition)",
        ..night_letter()
    };
    let lyrics = source.find(&other_album).expect("found without the album");
    assert_eq!(lyrics.timed.as_ref().map(Vec::len), Some(3));
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "once with the album, once without");
        assert_eq!(
            value(&query(&seen[0]), "album_name"),
            "Palette (Deluxe Edition)"
        );
        let second = query(&seen[1]);
        assert!(second.iter().all(|(key, _)| key != "album_name"));
        assert_eq!(value(&second, "track_name"), "밤편지");
        assert_eq!(value(&second, "duration"), "253");
    }
    // Kept: not asked for again.
    assert!(source.find(&other_album).is_some());
    assert_eq!(asked(), 2);

    // A song of an hour and a half: asked for without a length, and found.
    let long = Song {
        duration_ms: 90 * 60 * 1000,
        ..song("Words Only")
    };
    assert!(source.find(&long).is_some());
    let last = seen.lock().unwrap().last().cloned().unwrap();
    assert!(query(&last).iter().all(|(key, _)| key != "duration"));
    assert_eq!(asked(), 3);

    // A song the service knows under no album: asked for twice, remembered as none.
    let unknown = Song {
        album: "Some Album",
        ..song("Nobody Knows This")
    };
    assert_eq!(source.find(&unknown), None);
    assert_eq!(source.find(&unknown), None);
    assert_eq!(asked(), 5);
    server.stop();
}

/// A service that says it is asked too much is left alone for a good while, and
/// nothing is kept of the song that was asked for.
#[test]
fn a_service_that_is_asked_too_much_is_left_alone() {
    let seen = Arc::new(Mutex::new(0u32));
    let mut server = {
        let seen = seen.clone();
        HttpServer::start(move |_| {
            *seen.lock().unwrap() += 1;
            let wait = [("Retry-After", "30")];
            Reply::Bytes(response(429, "Too Many Requests", &wait, b""))
        })
    };
    let cache = tempfile::tempdir().unwrap();
    let source = Source::new(cache.path(), &server.url(""));
    assert_eq!(source.find(&night_letter()), None);
    assert_eq!(source.find(&song("Words Only")), None);
    assert_eq!(source.find(&night_letter()), None);
    assert_eq!(*seen.lock().unwrap(), 1, "one request, then none");
    assert!(!cache.path().join("lyrics").exists());
    server.stop();
}

/// Switched off while the first request of a lookup is out (a song the service does
/// not find under its album, which would be asked for again without one): nothing
/// more is sent, nothing of the answer is kept or shown, and nothing is asked once it
/// is off. Left on, the same lookup asks twice.
#[test]
fn switched_off_while_a_request_is_out_nothing_more_is_asked() {
    use std::sync::mpsc;
    let seen = Arc::new(Mutex::new(Vec::<Request>::new()));
    let (first_came, first_seen) = mpsc::channel::<()>();
    let (let_go, held) = mpsc::channel::<()>();
    let (first_came, held) = (Mutex::new(Some(first_came)), Mutex::new(held));
    let hold_first = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let server = {
        let (seen, hold_first) = (seen.clone(), hold_first.clone());
        HttpServer::start(move |request| {
            seen.lock().unwrap().push(request.clone());
            if hold_first.swap(false, std::sync::atomic::Ordering::AcqRel) {
                if let Some(came) = first_came.lock().unwrap().take() {
                    let _ = came.send(());
                }
                let _ = held.lock().unwrap().recv();
            }
            let body = br#"{"statusCode":404,"name":"TrackNotFound","message":"none"}"#;
            Reply::Bytes(response(404, "Not Found", &[], body))
        })
    };
    let base = server.url("");
    let cache = tempfile::tempdir().unwrap();
    let source = Arc::new(Source::new(cache.path(), &base));
    let elsewhere = Song {
        album: "Another Album",
        ..night_letter()
    };

    let lookup = {
        let source = source.clone();
        std::thread::spawn(move || source.find(&elsewhere))
    };
    first_seen
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the first request came");
    source.set_allowed(false);
    let_go.send(()).unwrap();
    assert_eq!(lookup.join().unwrap(), None);
    assert_eq!(seen.lock().unwrap().len(), 1, "one request, not two");
    let kept = cache.path().join("lyrics");
    assert!(!kept.exists() || std::fs::read_dir(&kept).unwrap().next().is_none());
    // Off: not asked at all.
    assert_eq!(source.find(&song("Words Only")), None);
    assert_eq!(seen.lock().unwrap().len(), 1);

    // On again, the same lookup asks under the album and then without it.
    source.set_allowed(true);
    assert_eq!(source.find(&elsewhere), None);
    assert_eq!(seen.lock().unwrap().len(), 3);
}

/// A service that answers anything at all, songs of any name, and the setting
/// switched as the listener likes: nothing is asked while it is off, nothing but the
/// four things that are told is ever sent, an answer that is no answer is not kept as
/// "there are none", and what the service has is found in the end. (A longer search:
/// `ONEUM_MODEL_SEEDS=5000`.)
#[test]
fn whatever_the_service_answers_only_the_song_is_told_and_only_when_allowed() {
    let seeds: u64 = std::env::var("ONEUM_MODEL_SEEDS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(60);
    let good = serde_json::json!({
        "id": 1, "trackName": "x", "artistName": "y", "duration": 9.0, "instrumental": false,
        "plainLyrics": PLAIN, "syncedLyrics": SYNCED,
    })
    .to_string();
    const PIECES: [&str; 14] = [
        "a", "&", "=", "#", "%41", "?", " ", "노래", "e\u{301}", "+", "/../", "\r\n", "🎵", "\"",
    ];
    for seed in 1..=seeds {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut dice = move |end: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            ((state >> 16) % end as u64) as usize
        };
        // What it answers next, and whether that says "there is no such song".
        let next: Arc<Mutex<(Vec<u8>, bool)>> = Arc::default();
        let seen: Arc<Mutex<Vec<Request>>> = Arc::default();
        let mut server = {
            let (next, seen) = (next.clone(), seen.clone());
            HttpServer::start(move |request| {
                seen.lock().unwrap().push(request.clone());
                Reply::Bytes(next.lock().unwrap().0.clone())
            })
        };
        let cache = tempfile::tempdir().unwrap();
        let mut told_none = std::collections::HashSet::new();
        for _ in 0..12 {
            let mut name = |least: usize| -> String {
                (0..least + dice(4))
                    .map(|_| PIECES[dice(PIECES.len())])
                    .collect()
            };
            let (title, artist, album) = (name(1), name(1), name(0));
            let song = Song {
                title: &title,
                artist: &artist,
                album: &album,
                duration_ms: [0, 700, 200_000, 9_000_000][dice(4)],
            };
            let mut body = good.clone().into_bytes();
            let mut none = false;
            let reply = match dice(12) {
                0 => response(500, "Internal Server Error", &[], b"oops"),
                1 => response(503, "Service Unavailable", &[("Retry-After", "1")], b""),
                2 => response(200, "OK", &[], b"<html>Sign in to this network</html>"),
                3 => response(200, "OK", &[], &body[..dice(body.len())]),
                4 => {
                    let at = dice(body.len());
                    body[at] = dice(256) as u8;
                    response(200, "OK", &[], &body[..body.len() - 1 - at.min(9)])
                }
                5 => response(302, "Found", &[("Location", "http://127.0.0.1:1/")], b""),
                6 => response(200, "OK", &[], b"[]"),
                7 => b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\n{\"plain".to_vec(),
                8 => Vec::new(),
                9 | 10 => {
                    none = true;
                    response(404, "Not Found", &[], b"{}")
                }
                _ => response(200, "OK", &[], &body),
            };
            let whole = reply == response(200, "OK", &[], good.as_bytes());
            *next.lock().unwrap() = (reply, none);
            let source = Source::new(cache.path(), &server.url(""));
            let at = |what: &str| format!("seed {seed}: {what}: {song:?}");
            let tellable = !title.trim().is_empty() && !artist.trim().is_empty();
            let key = format!("{song:?}");

            source.set_allowed(false);
            let before = seen.lock().unwrap().len();
            let kept = source.find(&song);
            assert_eq!(
                seen.lock().unwrap().len(),
                before,
                "{}",
                at("asked while off")
            );
            assert!(kept.is_none(), "{}", at("a song that was not asked for"));
            source.set_allowed(true);
            let found = source.find(&song);
            assert_eq!(found.is_some(), whole && tellable, "{}", at("found"));
            if none && tellable {
                told_none.insert(key.clone());
            }

            for request in &seen.lock().unwrap()[before..] {
                assert_eq!((request.method.as_str(), request.body.len()), ("GET", 0));
                let mut names: Vec<&str> = request
                    .headers
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect();
                names.sort_unstable();
                assert_eq!(
                    names,
                    ["accept-encoding", "connection", "host", "user-agent"]
                );
                for (name, told) in query(request) {
                    let meant = match name.as_str() {
                        "track_name" => title.trim(),
                        "artist_name" => artist.trim(),
                        "album_name" => album.trim(),
                        "duration" => ["1", "200"][usize::from(told != "1")],
                        _ => panic!("{}", at(&format!("told {name}"))),
                    };
                    assert_eq!(told, meant, "{}", at(&name));
                }
            }

            // Later the service answers as it should.
            *next.lock().unwrap() = (response(200, "OK", &[], good.as_bytes()), false);
            let later = Source::new(cache.path(), &server.url(""));
            let found = later.find(&song);
            let there = tellable && !told_none.contains(&key);
            assert_eq!(found.is_some(), there, "{}", at("found later"));
            // (So that the next song of the same name is a new one.)
            let _ = std::fs::remove_dir_all(cache.path().join("lyrics"));
            told_none.clear();
        }
        server.stop();
    }
}
