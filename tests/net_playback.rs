//! Playing a track of a media server on the network (`audio::remote`): what comes out
//! of the decoder is what comes out of it for the same file on disk, whether the file
//! is taken into memory as it arrives or read as it comes, whether or not the server
//! gives parts of a file, and whatever the network does once the file has arrived.
mod net_support;

use net_support::{FakeServer, HttpServer, Reply, Track, response};
use oneum::audio::decoder::TrackDecoder;
use oneum::audio::remote::RemoteFile;
use oneum::audio::source::Budget;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The formats of the fixtures and what a server calls them.
const KINDS: [(&str, &str); 11] = [
    ("gap_a.flac", "audio/flac"),
    ("gap_a.wav", "audio/wav"),
    ("gap_a.aiff", "audio/aiff"),
    ("gap_a.alac.m4a", "audio/mp4"),
    ("gap_a.aac.m4a", "audio/mp4"),
    ("gap_a.mp3", "audio/mpeg"),
    ("gap_a.ogg", "audio/ogg"),
    ("gap_a.opus", "audio/opus"),
    ("gap_a.wv", "audio/x-wavpack"),
    ("silence.ape", "audio/x-ape"),
    ("clusters_48k.mka", "audio/x-matroska"),
];

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn serve(names: &[(&str, &str)]) -> FakeServer {
    FakeServer::start(
        names
            .iter()
            .map(|(name, mime)| {
                let body = std::fs::read(fixture(name)).expect("fixture");
                Track::new(name, mime, body).into()
            })
            .collect(),
    )
}

fn rest_of(mut decoder: TrackDecoder) -> Vec<f32> {
    let (mut all, mut block) = (Vec::new(), Vec::new());
    while decoder.next(&mut block).expect("decodes") {
        all.extend_from_slice(&block);
    }
    all
}

fn from_file(name: &str, seek: Option<u64>) -> Vec<f32> {
    let mut decoder = TrackDecoder::open(&fixture(name)).expect("the file opens");
    if let Some(frame) = seek {
        decoder.seek(frame).expect("seeks");
    }
    rest_of(decoder)
}

/// Memory for everything, or for nothing (the file is then read as it comes).
fn budget(in_memory: bool) -> Arc<Budget> {
    Arc::new(Budget::new(if in_memory { 1 << 30 } else { 0 }))
}

fn from_server(url: &str, in_memory: bool, seek: Option<u64>) -> Vec<f32> {
    let file = RemoteFile::open(url).expect("the server answers");
    let (mut decoder, load) =
        TrackDecoder::open_remote_within(file, &budget(in_memory)).expect("opens");
    assert_eq!(load.is_some(), in_memory);
    assert_eq!(decoder.info().in_memory, in_memory);
    if let Some(frame) = seek {
        decoder.seek(frame).expect("seeks");
    }
    rest_of(decoder)
}

#[test]
fn a_servers_file_gives_the_same_samples_as_the_file_itself() {
    let server = serve(&KINDS);
    for (n, (name, _)) in KINDS.iter().enumerate() {
        let expected = from_file(name, None);
        assert!(!expected.is_empty());
        for in_memory in [true, false] {
            let heard = from_server(&server.media_url(n), in_memory, None);
            assert!(heard == expected, "{name}, in memory: {in_memory}");
        }
    }
}

#[test]
fn seeking_in_a_servers_file_lands_where_it_does_in_the_file() {
    let server = serve(&KINDS);
    for (n, (name, _)) in KINDS.iter().enumerate() {
        for frame in [1, 4_000, 20_000] {
            let expected = from_file(name, Some(frame));
            for in_memory in [true, false] {
                let heard = from_server(&server.media_url(n), in_memory, Some(frame));
                assert!(
                    heard == expected,
                    "{name} from frame {frame}, in memory: {in_memory}"
                );
            }
        }
    }
}

/// Some servers send a file only whole. Taken into memory it plays (and seeks) all the
/// same: what the decoder asks for ahead of the bytes that have arrived is waited for.
#[test]
fn a_server_that_gives_no_parts_of_a_file_still_plays_and_seeks() {
    let server = serve(&KINDS);
    server.set_refuse_ranges(true);
    for (n, (name, _)) in KINDS.iter().enumerate() {
        let heard = from_server(&server.media_url(n), true, None);
        assert!(heard == from_file(name, None), "{name}");
        let heard = from_server(&server.media_url(n), true, Some(20_000));
        assert!(
            heard == from_file(name, Some(20_000)),
            "{name} after a seek"
        );
    }
    assert_eq!(
        server.offset_requests(),
        0,
        "nothing was asked for that the server cannot give"
    );
}

/// Once the file is in memory the server is not needed any more: it can go away.
#[test]
fn a_file_that_has_arrived_plays_on_without_the_server() {
    let mut server = serve(&[("gap_a.flac", "audio/flac")]);
    let file = RemoteFile::open(&server.media_url(0)).expect("the server answers");
    let (decoder, load) = TrackDecoder::open_remote_within(file, &budget(true)).expect("opens");
    let load = load.expect("taken into memory");
    let started = Instant::now();
    while !load.is_complete() {
        assert!(started.elapsed() < Duration::from_secs(10), "never arrived");
        std::thread::sleep(Duration::from_millis(5));
    }
    server.stop();
    assert!(rest_of(decoder) == from_file("gap_a.flac", None));
}

/// A server that is gone, or does not have the file, is an error at once, not a wait.
#[test]
fn a_file_the_server_does_not_have_fails_at_once() {
    let mut server = serve(&[("gap_a.flac", "audio/flac")]);
    let missing = server.url("/media/99");
    let started = Instant::now();
    let error = RemoteFile::open(&missing).err().expect("no such file");
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    let url = server.media_url(0);
    server.stop();
    assert!(RemoteFile::open(&url).is_err(), "nobody listens there now");
    assert!(started.elapsed() < Duration::from_secs(5));
}

/// A file that is read as it comes and whose server goes away in the middle ends in
/// an error (or early), within the time a read is given, not in a hang.
#[test]
fn a_server_that_goes_away_mid_file_does_not_hang_the_decoder() {
    let mut server = serve(&[("gap_a.wav", "audio/wav")]);
    let file = RemoteFile::open(&server.media_url(0)).expect("the server answers");
    let (mut decoder, _) = TrackDecoder::open_remote_within(file, &budget(false)).expect("opens");
    let mut block = Vec::new();
    assert!(decoder.next(&mut block).expect("the start decodes"));
    server.stop();
    let started = Instant::now();
    let mut frames = block.len();
    // To its end, or to the error the missing server makes of it.
    while let Ok(true) = decoder.next(&mut block) {
        frames += block.len();
    }
    assert!(started.elapsed() < Duration::from_secs(15));
    assert!(frames <= from_file("gap_a.wav", None).len());
}

/// A connection that is cut in the middle of a song (the network away for a moment, a
/// server that closes what has been open for long) is made anew at the place it
/// stopped at: the song is whole, in memory and read as it comes.
#[test]
fn a_connection_cut_in_the_middle_of_a_song_is_made_anew() {
    use net_support::{HttpServer, Reply};
    use std::sync::Mutex;
    let body = std::fs::read(fixture("gap_a.flac")).expect("fixture");
    let seen = Arc::new(Mutex::new(Vec::<usize>::new()));
    let server = {
        let (body, seen) = (body.clone(), seen.clone());
        HttpServer::start(move |request| {
            let from: usize = request
                .header("range")
                .and_then(|range| range.strip_prefix("bytes="))
                .and_then(|range| range.trim_end_matches('-').parse().ok())
                .unwrap_or(0);
            seen.lock().unwrap().push(from);
            let part = &body[from.min(body.len())..];
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Type: audio/flac\r\n\
                 Accept-Ranges: bytes\r\nContent-Range: bytes {from}-{}/{}\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len() - 1,
                body.len(),
                part.len()
            );
            let mut bytes = head.into_bytes();
            // What is asked for from the start ends after a third of what was
            // announced; what is asked for from a place in the file arrives whole.
            bytes.extend_from_slice(if from == 0 {
                &part[..part.len() / 3]
            } else {
                part
            });
            Reply::Bytes(bytes)
        })
    };
    let expected = from_file("gap_a.flac", None);
    for in_memory in [true, false] {
        seen.lock().unwrap().clear();
        let heard = from_server(&server.url("/song.flac"), in_memory, None);
        assert!(heard == expected, "in memory: {in_memory}");
        let seen = seen.lock().unwrap();
        assert!(
            seen.contains(&(body.len() / 3)),
            "asked anew where the first connection ended: {seen:?}"
        );
    }
}

/// Some servers give a file in parts of a size of their own: asked for everything
/// from a place on, they answer with the next so many bytes, and say in the answer
/// where the part ends. The end of such an answer is not the end of the file: the next
/// part is asked for, and the song is whole, taken into memory or read as it comes,
/// from its start and after a seek. (Once the end of the first part read by the
/// decoder was the end of the song, without a word.)
#[test]
fn a_server_that_answers_in_parts_of_its_own_size_gives_the_whole_song() {
    let server = serve(&KINDS);
    // 64 KiB a part (the uncompressed fixtures are three parts), and 4 KiB (every
    // fixture is several).
    for limit in [64 << 10, 4 << 10] {
        server.set_part_limit(limit);
        for (n, (name, _)) in KINDS.iter().enumerate() {
            for seek in [None, Some(20_000)] {
                let expected = from_file(name, seek);
                assert!(!expected.is_empty());
                for in_memory in [true, false] {
                    let heard = from_server(&server.media_url(n), in_memory, seek);
                    assert!(
                        heard == expected,
                        "{name} in parts of {limit} bytes, from {seek:?}, in memory: \
                         {in_memory}: {} of {} samples",
                        heard.len(),
                        expected.len()
                    );
                }
            }
        }
    }
}

/// A server whose answers end early again and again (the connection is closed in the
/// middle of the first answer, and right after the head of every one that follows) is
/// a song that could not be read, not a song at its end: played on as if it were, it
/// would be over after a third of it without a word.
#[test]
fn answers_that_keep_ending_early_are_an_error_not_the_end() {
    use net_support::{HttpServer, Reply, response};
    let body = std::fs::read(fixture("gap_a.flac")).expect("fixture");
    let server = HttpServer::start(move |request| {
        let from: usize = request
            .header("range")
            .and_then(|range| range.strip_prefix("bytes="))
            .and_then(|range| range.trim_end_matches('-').parse().ok())
            .unwrap_or(0);
        let part = &body[from.min(body.len())..];
        // (The file's last bytes, which the reader looks at for tags when it opens
        // the file, are given whole.)
        if from + 4096 >= body.len() {
            let range = format!("bytes {from}-{}/{}", body.len() - 1, body.len());
            return Reply::Bytes(response(
                206,
                "Partial Content",
                &[("Content-Type", "audio/flac"), ("Content-Range", &range)],
                part,
            ));
        }
        let head = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Type: audio/flac\r\n\
             Accept-Ranges: bytes\r\nContent-Range: bytes {from}-{}/{}\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len() - 1,
            body.len(),
            part.len()
        );
        let mut bytes = head.into_bytes();
        if from == 0 {
            bytes.extend_from_slice(&part[..part.len() * 3 / 5]);
        }
        Reply::Bytes(bytes)
    });
    let whole = from_file("gap_a.flac", None).len();
    for in_memory in [true, false] {
        let file = RemoteFile::open(&server.url("/song.flac")).expect("the server answers");
        let (mut decoder, _) =
            TrackDecoder::open_remote_within(file, &budget(in_memory)).expect("opens");
        let (mut read, mut block) = (0, Vec::new());
        let ended = loop {
            match decoder.next(&mut block) {
                Ok(true) => read += block.len(),
                Ok(false) => break true,
                Err(_) => break false,
            }
        };
        assert!(read > 0 && read < whole, "{read} of {whole} samples");
        assert!(
            !ended,
            "in memory: {in_memory}: the song is not over, it could not be read"
        );
    }
}

/// A chained Ogg file (one stream after the other in one file: a recording of an
/// internet radio) on a server is gone to places in, in any of its streams, like the
/// file on disk: taken into memory or read as it comes, from a server that gives
/// parts of a file and from one that gives it only whole. Read as it comes from
/// such a server, the file can only be read on in and never gone back in: the
/// streams before the place are read through, without being decoded.
#[test]
fn a_place_in_a_later_stream_of_a_servers_chained_file_is_found() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("chained.ogg");
    let streams =
        ["gap_a.ogg", "gap_b.ogg"].map(|name| std::fs::read(fixture(name)).expect("fixture"));
    let bytes = streams.concat();
    std::fs::write(&path, &bytes).expect("written");
    let local = |seek: Option<u64>| {
        let mut decoder = TrackDecoder::open(&path).expect("the file opens");
        if let Some(frame) = seek {
            decoder.seek(frame).expect("seeks");
        }
        rest_of(decoder)
    };
    let whole = local(None);
    let frames = whole.len() as u64 / 2;
    let second = frames / 2;
    let server = FakeServer::start(vec![Track::new("Radio", "audio/ogg", bytes).into()]);
    let url = server.media_url(0);
    for (in_memory, parts) in [(true, true), (false, true), (true, false), (false, false)] {
        let how = format!("in memory: {in_memory}, parts: {parts}");
        server.set_refuse_ranges(!parts);
        assert!(from_server(&url, in_memory, None) == whole, "{how}");
        for frame in [
            20_000,
            second - 1,
            second,
            second + 1,
            second + 20_000,
            frames - 100,
            frames + 5,
        ] {
            let heard = from_server(&url, in_memory, Some(frame));
            assert!(heard == local(Some(frame)), "{how}: from {frame}");
        }
    }
}

/// A server that answers a request for the file from byte `from` on with the part
/// from there, as a server that gives parts does: `held` bytes of what is asked for
/// from the start at once and the rest only when `open` is set, everything else at
/// once. `ranged` says whether a request for a part that begins later is answered
/// with that part (or with the whole file, as by a server that gives none). The
/// requests for a later part are counted in `later`.
fn held_server(
    body: Vec<u8>,
    held: usize,
    open: Arc<std::sync::atomic::AtomicBool>,
    ranged: bool,
    later: Arc<std::sync::atomic::AtomicUsize>,
) -> net_support::HttpServer {
    use net_support::{HttpServer, Reply, response};
    use std::sync::atomic::Ordering;
    HttpServer::start(move |request| {
        let from: usize = request
            .header("range")
            .and_then(|range| range.strip_prefix("bytes="))
            .and_then(|range| range.trim_end_matches('-').parse().ok())
            .unwrap_or(0);
        if from > 0 {
            later.fetch_add(1, Ordering::AcqRel);
            if !ranged {
                return Reply::Bytes(response(200, "OK", &[], &body));
            }
            let range = format!("bytes {from}-{}/{}", body.len() - 1, body.len());
            return Reply::Bytes(response(
                206,
                "Partial Content",
                &[("Accept-Ranges", "bytes"), ("Content-Range", &range)],
                &body[from.min(body.len())..],
            ));
        }
        let head = format!(
            "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\n\
             Content-Range: bytes 0-{}/{}\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n",
            body.len() - 1,
            body.len(),
            body.len()
        );
        let mut first = head.into_bytes();
        first.extend_from_slice(&body[..held]);
        Reply::Held {
            first,
            rest: body[held..].to_vec(),
            open: open.clone(),
        }
    })
}

/// Opens the file at `url` (taken into memory) on a thread of its own and gives the
/// decoder, or `None` if it has not opened within ten seconds.
fn opened_within_ten_seconds(
    url: String,
) -> Option<(TrackDecoder, oneum::audio::source::LoadCompletion)> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let file = RemoteFile::open(&url).expect("the server answers");
        let opened = TrackDecoder::open_remote_within(file, &budget(true)).expect("opens");
        let _ = tx.send(opened);
    });
    let (decoder, load) = rx.recv_timeout(Duration::from_secs(10)).ok()?;
    Some((decoder, load.expect("taken into memory")))
}

/// A decoder that looks at the end of a file when it opens it (an MP4 file keeps its
/// tables there) does not wait for the whole file to come from a slow server: after
/// a moment it asks the server for the end itself. (It waited for every file of up
/// to four megabytes: the song did not open until all of it had arrived, and from
/// a slow server it was passed over as one that gives no sound.) Once the rest has
/// come, the song is the file's, to the sample.
#[test]
fn a_file_that_comes_slowly_is_opened_before_all_of_it_is_there() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    for name in ["gap_a.aac.m4a", "gap_a.alac.m4a"] {
        // The fixture with a quarter of a megabyte of nothing (a `free` box) between
        // its audio and its tables, which are at its end: as far apart as they are in
        // a song of some length. (A reader walks through less than that to come to
        // the tables, and what it walks through is what the loader brings next.)
        let file = std::fs::read(fixture(name)).expect("fixture");
        let tables = file
            .windows(4)
            .rposition(|name| name == b"moov")
            .expect("the tables")
            - 4;
        const ROOM: u32 = 256 << 10;
        let mut body = file[..tables].to_vec();
        body.extend_from_slice(&ROOM.to_be_bytes());
        body.extend_from_slice(b"free");
        body.resize(tables + ROOM as usize, 0);
        body.extend_from_slice(&file[tables..]);
        let (open, later) = (Arc::new(AtomicBool::new(false)), Arc::default());
        // The audio comes, and the beginning of what follows it; the rest is held
        // back until the song has opened.
        let server = held_server(body, tables + 16, open.clone(), true, Arc::clone(&later));
        let opened = opened_within_ten_seconds(server.url("/song.m4a"));
        // Opened with most of the file still to come, and its beginning plays.
        let first = opened.map(|(mut decoder, load)| {
            let mut block = Vec::new();
            let played = decoder.next(&mut block).expect("decodes");
            (decoder, load.is_complete(), played, block)
        });
        // (Let go of before anything is asserted: the threads of the server and of
        // the loader end with it.)
        open.store(true, Ordering::Release);
        let (decoder, complete, played, mut heard) =
            first.unwrap_or_else(|| panic!("{name}: not opened while the file was held back"));
        assert!(played && !complete, "{name}");
        let later: &AtomicUsize = &later;
        assert!(later.load(Ordering::Acquire) >= 1, "{name}");
        heard.extend(rest_of(decoder));
        assert!(heard == from_file(name, None), "{name}");
    }
}

/// A server that answered the first request as one that gives parts of a file, and
/// answers a request for a later part with the whole file: the reader that asked
/// goes back to waiting for the bytes to come in order, and the song plays. (Waiting
/// is all it did before; asked for and refused, the read must not be the song's
/// end.)
#[test]
fn a_server_that_gives_no_parts_after_all_is_waited_for() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let name = "gap_a.aac.m4a";
    let body = std::fs::read(fixture(name)).expect("fixture");
    let (open, later) = (Arc::new(AtomicBool::new(false)), Arc::default());
    let server = held_server(body, 1 << 10, open.clone(), false, Arc::clone(&later));
    let url = server.url("/song.m4a");
    // The rest of the file comes once the server has been asked for a later part
    // (and has refused): nothing but the loader can bring the end of the file now.
    let release = {
        let (open, later): (_, Arc<AtomicUsize>) = (open.clone(), Arc::clone(&later));
        std::thread::spawn(move || {
            let started = Instant::now();
            while later.load(Ordering::Acquire) == 0 && started.elapsed() < Duration::from_secs(8) {
                std::thread::sleep(Duration::from_millis(2));
            }
            let asked = later.load(Ordering::Acquire);
            open.store(true, Ordering::Release);
            asked
        })
    };
    let opened = opened_within_ten_seconds(url);
    open.store(true, Ordering::Release);
    assert_eq!(release.join().expect("joins"), 1, "asked for a later part");
    let (decoder, _) = opened.expect("opens once the file has come");
    assert!(rest_of(decoder) == from_file(name, None));
    assert_eq!(
        later.load(Ordering::Acquire),
        1,
        "not asked again for what the server does not give"
    );
}

/// A track of a server that is fed anew (a seek, the next round of a repeated section,
/// a setting that begins the feed again) is read on from where it is in memory: the
/// server is not asked for the file a second time.
#[test]
fn a_servers_track_that_is_fed_anew_is_not_fetched_again() {
    use oneum::audio::feed::{NextSlot, NextTrack, TrackRequest};
    use oneum::audio::{Engine, EngineEvent, ReplayGainSettings};
    use oneum::model::ReplayGainTags;
    let server = serve(&[("gap_a.flac", "audio/flac")]);
    let (mut engine, mut renderer) =
        Engine::new_offline(44_100, 1.0, ReplayGainSettings::default());
    let request = TrackRequest {
        item_id: 1,
        track_id: -1,
        path: PathBuf::from(server.media_url(0)),
        replaygain: ReplayGainTags::default(),
        crossfade_ms: 0,
    };
    let slot = NextSlot::new();
    slot.set(NextTrack::End);
    // Plays until `frames` have been heard of the feed that is on, or to its end.
    let mut play = |engine: &mut Engine, frames: u64| -> bool {
        let mut out = vec![0f32; 1024];
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            assert!(Instant::now() < deadline, "the feed did not get there");
            let mut events = Vec::new();
            engine.poll(&mut events);
            if events
                .iter()
                .any(|event| matches!(event, EngineEvent::Drained { .. }))
            {
                return true;
            }
            match engine.active_buffered() {
                Some((buffered, finished)) if buffered >= 512 || finished => {
                    renderer.render(&mut out, 2);
                    if engine.shared().position().1 >= frames {
                        return false;
                    }
                }
                _ => std::thread::sleep(Duration::from_millis(1)),
            }
        }
    };
    engine
        .start_feed(request.clone(), 0, slot.clone())
        .expect("feed starts");
    engine.set_playing(true);
    assert!(!play(&mut engine, 8_000), "still playing");
    // How often the file has been asked for from its first byte. (Not counted: a
    // part further in, which a decoder that looks at the end of a file asks for
    // itself when the bytes take more than a moment to come, as they may on a
    // machine that is busy.)
    let fetched = || server.media_requests() - server.offset_requests();
    let asked = fetched();
    assert!(asked >= 1);
    for start_ms in [500, 100, 900] {
        engine
            .start_feed(request.clone(), start_ms, slot.clone())
            .expect("feed starts");
        assert!(!play(&mut engine, 2_000), "plays on from {start_ms} ms");
    }
    assert!(play(&mut engine, u64::MAX), "plays to its end");
    assert_eq!(fetched(), asked, "the file was not asked for again");
    // Stopped, the file is let go of: played again, it is asked for again.
    engine.stop_feeds();
    engine.start_feed(request, 0, slot).expect("feed starts");
    assert!(play(&mut engine, u64::MAX));
    assert_eq!(fetched(), asked + 1);
}

/// A song that is stopped while its server has not answered yet keeps no file: the
/// answer comes to a decode thread nobody listens to any more, and what that thread
/// then takes into memory is not kept for the song that plays (nothing plays). Played
/// again, the song is asked of the server again, as after any stop. (Once the late
/// thread put its file in the place of the kept one: it stayed in memory with nothing
/// playing, and when another song had been started meanwhile, in the place of that
/// song's file.)
#[test]
fn a_song_stopped_before_its_server_answered_keeps_no_file() {
    use net_support::{HttpServer, Reply, response};
    use oneum::audio::feed::{NextSlot, NextTrack, TrackRequest};
    use oneum::audio::{Engine, EngineEvent, ReplayGainSettings};
    use oneum::model::ReplayGainTags;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let body = std::fs::read(fixture("gap_a.flac")).expect("fixture");
    let (asked, answered) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let server = {
        let (asked, answered) = (asked.clone(), answered.clone());
        HttpServer::start(move |request| {
            let from: usize = request
                .header("range")
                .and_then(|range| range.strip_prefix("bytes="))
                .and_then(|range| range.trim_end_matches('-').parse().ok())
                .unwrap_or(0);
            // The first request for the file is answered late.
            if from == 0 && asked.fetch_add(1, Ordering::AcqRel) == 0 {
                std::thread::sleep(Duration::from_millis(300));
            }
            let range = format!("bytes {from}-{}/{}", body.len() - 1, body.len());
            let answer = response(
                206,
                "Partial Content",
                &[
                    ("Content-Type", "audio/flac"),
                    ("Accept-Ranges", "bytes"),
                    ("Content-Range", &range),
                ],
                &body[from.min(body.len())..],
            );
            if from == 0 {
                answered.fetch_add(1, Ordering::AcqRel);
            }
            Reply::Bytes(answer)
        })
    };
    let (mut engine, mut renderer) =
        Engine::new_offline(44_100, 1.0, ReplayGainSettings::default());
    let request = TrackRequest {
        item_id: 1,
        track_id: -1,
        path: PathBuf::from(server.url("/song.flac")),
        replaygain: ReplayGainTags::default(),
        crossfade_ms: 0,
    };
    let slot = NextSlot::new();
    slot.set(NextTrack::End);
    engine
        .start_feed(request.clone(), 0, slot.clone())
        .expect("feed starts");
    // Stopped while the decode thread waits for the server's answer…
    let started = Instant::now();
    while asked.load(Ordering::Acquire) == 0 {
        assert!(started.elapsed() < Duration::from_secs(10), "never asked");
        std::thread::sleep(Duration::from_millis(1));
    }
    engine.stop_feeds();
    // …which comes, and is read by that thread, afterwards.
    while answered.load(Ordering::Acquire) == 0 {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "never answered"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(300));
    // Played again: the file is not there, and the server is asked for it.
    engine.start_feed(request, 0, slot).expect("feed starts");
    engine.set_playing(true);
    let mut out = vec![0f32; 1024];
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        assert!(Instant::now() < deadline, "the song did not play");
        let mut events = Vec::new();
        engine.poll(&mut events);
        if events
            .iter()
            .any(|event| matches!(event, EngineEvent::Drained { .. }))
        {
            break;
        }
        match engine.active_buffered() {
            Some((buffered, finished)) if buffered >= 512 || finished => {
                renderer.render(&mut out, 2);
            }
            _ => std::thread::sleep(Duration::from_millis(1)),
        }
    }
    assert_eq!(
        answered.load(Ordering::Acquire),
        2,
        "the song was asked of the server again"
    );
}

/// A seek whose part of the file cannot be had from the server (it fails asked for
/// a place in the file) is a song that could not be read, not a song at its end:
/// played on as if it were, it would be passed over without a word.
#[test]
fn a_seek_the_server_cannot_answer_is_an_error_not_the_end() {
    use net_support::{HttpServer, Reply, response};
    let body = std::fs::read(fixture("gap_a.flac")).expect("fixture");
    let server = HttpServer::start(move |request| {
        if request
            .header("range")
            .is_some_and(|range| range != "bytes=0-")
        {
            return Reply::Bytes(response(500, "Internal Server Error", &[], b""));
        }
        let range = format!("bytes 0-{}/{}", body.len() - 1, body.len());
        Reply::Bytes(response(
            206,
            "Partial Content",
            &[
                ("Content-Type", "audio/flac"),
                ("Accept-Ranges", "bytes"),
                ("Content-Range", &range),
            ],
            &body,
        ))
    });
    let file = RemoteFile::open(&server.url("/song.flac")).expect("the server answers");
    let (mut decoder, _) = TrackDecoder::open_remote_within(file, &budget(false)).expect("opens");
    let frames = from_file("gap_a.flac", None).len() as u64 / 2;
    // Read on to past the middle, then back to near the start: that place is asked
    // of the server anew.
    let mut block = Vec::new();
    let mut read = 0u64;
    while read < frames * 3 / 4 {
        assert!(decoder.next(&mut block).expect("decodes"));
        read += block.len() as u64 / 2;
    }
    let failed = decoder
        .seek(frames / 10)
        .err()
        .or_else(|| decoder.next(&mut block).err());
    assert!(
        failed.is_some(),
        "the seek or the read after it says the file could not be read"
    );
}

/// A place that has not arrived yet, asked for of a NAS whose disks have gone to sleep
/// meanwhile (a long pause): the first answer does not come in time, and the place is
/// asked for once more. (Takes as long as a server is waited for: ten seconds.)
#[test]
fn a_place_asked_of_a_server_that_was_asleep_is_asked_for_again() {
    use net_support::{HttpServer, Reply, response};
    use std::io::{Read, Seek, SeekFrom};
    use std::sync::atomic::{AtomicUsize, Ordering};
    // (Longer than what is read through to get to a place that is near.)
    let body: Vec<u8> = (0..2_000_000u32).map(|n| (n % 251) as u8).collect();
    let asked = Arc::new(AtomicUsize::new(0));
    let server = {
        let (body, asked) = (body.clone(), asked.clone());
        HttpServer::start(move |request| {
            let from: usize = request
                .header("range")
                .and_then(|range| range.strip_prefix("bytes="))
                .and_then(|range| range.trim_end_matches('-').parse().ok())
                .unwrap_or(0);
            if from > 0 && asked.fetch_add(1, Ordering::AcqRel) == 0 {
                return Reply::Stall;
            }
            let range = format!("bytes {from}-{}/{}", body.len() - 1, body.len());
            Reply::Bytes(response(
                206,
                "Partial Content",
                &[("Content-Type", "audio/wav"), ("Content-Range", &range)],
                &body[from..],
            ))
        })
    };
    let mut source = RemoteFile::open(&server.url("/song.wav"))
        .expect("the server answers")
        .into_source();
    let mut piece = [0u8; 100];
    source.read_exact(&mut piece).expect("the beginning");
    assert_eq!(piece[..], body[..100]);
    source.seek(SeekFrom::Start(1_500_000)).expect("sought");
    source
        .read_exact(&mut piece)
        .expect("the place it is at now");
    assert_eq!(piece[..], body[1_500_000..1_500_100]);
    assert_eq!(asked.load(Ordering::Acquire), 2);
}

/// A file that is replaced on the server while it plays (its tags written anew, which
/// moves the sound in it): what is at the same place in the new one is not what comes
/// next in the song. It is heard up to there, and then it is an error; not the new
/// file's bytes taken for the old one's. A part whose length the server leaves open
/// (`*`) says nothing of another file.
#[test]
fn a_file_replaced_on_the_server_is_not_played_on_with() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    const PART: usize = 60_000;
    let old = std::fs::read(fixture("gap_a.wav")).expect("fixture");
    // The same song with a chunk of tags in front of its sound.
    let mut new = old[..12].to_vec();
    new.extend_from_slice(b"LIST\x0a\x00\x00\x00INFOabcdef");
    new.extend_from_slice(&old[12..]);
    for (replaced, starred) in [(true, false), (false, true)] {
        for in_memory in [true, false] {
            let (old, new) = (old.clone(), new.clone());
            let answers = AtomicUsize::new(0);
            let server = HttpServer::start(move |request| {
                let from: usize = request
                    .header("range")
                    .and_then(|range| range.strip_prefix("bytes="))
                    .and_then(|range| range.trim_end_matches('-').parse().ok())
                    .expect("a part is asked for");
                let first = answers.fetch_add(1, Ordering::SeqCst) == 0;
                let file = if replaced && !first { &new } else { &old };
                let end = (from + PART).min(file.len());
                let length = match starred && !first {
                    true => "*".to_string(),
                    false => file.len().to_string(),
                };
                let range = format!("bytes {from}-{}/{length}", end - 1);
                Reply::Bytes(response(
                    206,
                    "Partial Content",
                    &[("Content-Range", &range)],
                    &file[from..end],
                ))
            });
            let file = RemoteFile::open(&server.url("/song.wav")).expect("the server answers");
            // (Where the file is told to be another one right as it is opened, it is
            // not opened.)
            let decoder = TrackDecoder::open_remote_within(file, &budget(in_memory));
            let (mut heard, mut block) = (Vec::new(), Vec::new());
            let ended = decoder.map_err(|_| ()).and_then(|(mut decoder, _)| {
                loop {
                    match decoder.next(&mut block) {
                        Ok(true) => heard.extend_from_slice(&block),
                        Ok(false) => break Ok(()),
                        Err(_) => break Err(()),
                    }
                }
            });
            let whole = from_file("gap_a.wav", None);
            assert!(
                whole.starts_with(&heard),
                "other sound than the song's, in memory: {in_memory}"
            );
            match replaced {
                true => assert_eq!(ended, Err(()), "in memory: {in_memory}"),
                false => assert!(ended.is_ok() && heard.len() == whole.len()),
            }
        }
    }
}
