//! Servers that do whatever servers have ever done, at random: what is heard of their
//! songs is the songs, or an error that is told; never other bytes, never a song that
//! is over in its middle, never a wait without an end.
//!
//! Every run is made from its seed. A longer search: `ONEUM_MODEL_SEEDS=5000`.
mod net_support;

use net_support::{HttpServer, Reply, Request, response};
use oneum::audio::decoder::TrackDecoder;
use oneum::audio::remote::RemoteFile;
use oneum::audio::source::Budget;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// xorshift64*: the same seed gives the same numbers.
#[derive(Clone)]
struct Dice(u64);

impl Dice {
    fn new(seed: u64) -> Dice {
        Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// A number below `n`.
    fn below(&mut self, n: usize) -> usize {
        ((self.next() >> 11) % n.max(1) as u64) as usize
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
}

fn seeds(usual: u64) -> std::ops::RangeInclusive<u64> {
    let number = |name: &str| std::env::var(name).ok().and_then(|n| n.parse().ok());
    let first = number("ONEUM_MODEL_FIRST").unwrap_or(1u64);
    first..=first + number("ONEUM_MODEL_SEEDS").unwrap_or(usual) - 1
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// What a server may do wrong (or in a way of its own) in one run, each with its
/// chance per answer: one in this many, 0 never.
#[derive(Debug, Clone, Default)]
struct Habits {
    /// Answers with at most so many bytes, and says so.
    parts: usize,
    /// Closes the connection in the middle of the body.
    cuts: usize,
    /// Closes it before the head is complete.
    beheads: usize,
    /// Answers a request for a part with the whole file.
    whole: usize,
    /// Answers with another part than the one asked for, and says so.
    elsewhere: usize,
    /// Answers with an error.
    refuses: usize,
    /// Sends the body in chunks of odd sizes, with extensions and trailers.
    chunks: usize,
    /// Says `100 Continue` first.
    interim: usize,
    /// Sends the request on to another address of the same server.
    redirects: usize,
    /// Says nothing of the body's length: it ends where the connection does.
    wordless: usize,
    /// Leaves the file's length open in the range of a part.
    starred: usize,
    /// Sends everything in small pieces.
    pieces: usize,
    /// After so many answers the file is another one.
    changes_after: usize,
    /// Never gives parts at all.
    no_ranges: bool,
}

struct Wild {
    dice: u64,
    habits: Habits,
    file: Vec<u8>,
    other: Vec<u8>,
    /// How often each place was asked for, and how many answers had the file in them.
    asked: Mutex<(HashMap<String, usize>, usize)>,
    /// Whether the first answer named the file's length: only then can it be told
    /// that a later one is of another file.
    named: AtomicBool,
    log: Mutex<Vec<String>>,
}

/// `bytes` as chunks of odd sizes.
fn chunked(dice: &mut Dice, bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let size = match dice.below(4) {
            0 => 1,
            1 => 1 + dice.below(50),
            2 => 1 + dice.below(9000),
            _ => 1 + dice.below(60_000),
        };
        let (piece, after) = rest.split_at(size.min(rest.len()));
        let line = match dice.below(4) {
            0 => format!("{:x}\r\n", piece.len()),
            1 => format!("{:X};name=v\r\n", piece.len()),
            2 => format!("{:06x}\r\n", piece.len()),
            _ => format!("{:x} \r\n", piece.len()),
        };
        out.extend_from_slice(line.as_bytes());
        out.extend_from_slice(piece);
        out.extend_from_slice(b"\r\n");
        rest = after;
    }
    out.extend_from_slice(match dice.below(3) {
        0 => b"0\r\n\r\n",
        1 => b"0\r\nX-Sum: 1\r\nX-More: 2\r\n\r\n",
        _ => b"000;last\r\n\r\n",
    });
    out
}

impl Wild {
    fn answer(&self, request: &Request) -> Reply {
        let from: Option<usize> = request
            .header("range")
            .and_then(|range| range.strip_prefix("bytes="))
            .and_then(|range| range.trim_end_matches('-').parse().ok());
        let start = from.unwrap_or(0);
        let nth = {
            let mut asked = self.asked.lock().unwrap();
            let nth = asked
                .0
                .entry(format!("{} {start}", request.path))
                .or_default();
            *nth += 1;
            *nth
        };
        // (Decided by what is asked and how often it was, not by the order in which
        // the threads of the player come.)
        let mut dice = Dice::new(self.dice ^ ((start as u64) << 20) ^ ((nth as u64) << 50));
        let h = &self.habits;
        let mut one_in = |n: usize| n > 0 && dice.one_in(n);
        let (cut, behead, whole, elsewhere, refuse) = (
            one_in(h.cuts),
            one_in(h.beheads),
            one_in(h.whole),
            one_in(h.elsewhere),
            one_in(h.refuses),
        );
        let (chunks, interim, redirect, wordless, starred, pieces) = (
            one_in(h.chunks),
            one_in(h.interim),
            one_in(h.redirects),
            one_in(h.wordless),
            one_in(h.starred),
            one_in(h.pieces),
        );
        let note = |what: String| {
            self.log
                .lock()
                .unwrap()
                .push(format!("{} from {from:?} (#{nth}): {what}", request.path));
        };
        if redirect && !request.path.starts_with("/moved") {
            note("sent on".into());
            let to = ["/moved.x", "moved.x", "./a/../moved.x"][dice.below(3)];
            let to = match dice.one_in(3) {
                true => format!("http://{}/moved.x", request.server),
                false => to.to_string(),
            };
            let status = [301, 302, 303, 307, 308][dice.below(5)];
            return Reply::Bytes(response(status, "Moved", &[("Location", &to)], b"gone"));
        }
        if refuse {
            let status = [500, 503, 404, 416, 403, 206][dice.below(6)];
            note(format!("refused with {status}"));
            // (A 206 without its range is no answer either.)
            return Reply::Bytes(response(status, "No", &[], b"sorry, not now"));
        }
        let total = {
            let mut asked = self.asked.lock().unwrap();
            asked.1 += 1;
            asked.1
        };
        let changed = h.changes_after > 0 && total > h.changes_after;
        let file = if changed { &self.other } else { &self.file };
        let mut head = String::new();
        if interim {
            for _ in 0..1 + dice.below(3) {
                head.push_str("HTTP/1.1 100 Continue\r\nX-Now: 1\r\n\r\n");
            }
        }
        // (Whoever gives parts of its own size does so from the first answer on.)
        let whole = h.no_ranges || whole && !(total == 1 && h.parts > 0);
        let (body, ranged) = if whole || from.is_none() {
            (&file[..], false)
        } else {
            let start = match elsewhere {
                true => dice.below(file.len()),
                false => start,
            };
            if start >= file.len() {
                note("416".into());
                return Reply::Bytes(response(416, "Range Not Satisfiable", &[], b""));
            }
            let end = match h.parts {
                0 => file.len(),
                limit => (start + 1 + dice.below(limit)).min(file.len()),
            };
            // (Not in the first answer of a server that gives parts of its own size:
            // the first part would be all that is known of the file.)
            let length = match starred && !(total == 1 && h.parts > 0) {
                true => "*".to_string(),
                false => file.len().to_string(),
            };
            head.push_str(&format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{length}\r\n",
                end - 1,
            ));
            (&file[start..end], true)
        };
        if !ranged {
            head.push_str("HTTP/1.1 200 OK\r\n");
        }
        head.push_str("Content-Type: audio/flac\r\nconnection:close\r\n");
        // (Nobody can tell that a body of no stated length was cut short: such a
        // server does not cut, unless the range says where the body ends.)
        let wordless = wordless && !chunks;
        let mut cut = cut && !(wordless && (starred || !ranged));
        let mut bytes = if chunks {
            head.push_str("Transfer-Encoding: chunked\r\n");
            chunked(&mut dice, body)
        } else {
            if !wordless {
                head.push_str(&format!("Content-Length: {}\r\n", body.len()));
            }
            body.to_vec()
        };
        if cut {
            let at = match dice.below(3) {
                0 => 0,
                1 => dice.below(bytes.len()),
                _ => bytes.len() - 1 - dice.below(bytes.len().min(40)),
            };
            // (Chunks that lose nothing but the end of their last line are whole.)
            cut = !chunks || at + 60 < bytes.len();
            if cut {
                bytes.truncate(at);
            }
        }
        if total == 1 {
            // (A body in chunks names its length no more than one that just ends.)
            let named = if ranged {
                !starred
            } else {
                !wordless && !chunks
            };
            self.named.store(named, Ordering::Release);
        }
        head.push_str("\r\n");
        let mut all = head.into_bytes();
        let head_len = all.len();
        all.extend_from_slice(&bytes);
        if behead {
            all.truncate(dice.below(head_len));
        }
        note(format!(
            "ranged {ranged}, elsewhere {elsewhere}, {} of {} bytes, chunks {chunks}, \
             wordless {wordless}, starred {starred}, cut {cut}, beheaded {behead}, changed {changed}",
            all.len(),
            file.len()
        ));
        if pieces {
            // (Small ones first, so that head and body are split anywhere.)
            let lengths = (0..5).map(|_| 1 + dice.below(400)).chain([20_000]);
            return Reply::Pieces {
                bytes: all,
                lengths: lengths.collect(),
                pause: Duration::from_micros(200),
            };
        }
        Reply::Bytes(all)
    }
}

const SONGS: [&str; 11] = [
    "gap_a.flac",
    "gap_a.wav",
    "gap_a.aiff",
    "gap_a.alac.m4a",
    "gap_a.aac.m4a",
    "gap_a.mp3",
    "gap_a.ogg",
    "gap_a.opus",
    "gap_a.wv",
    "silence.ape",
    "clusters_48k.mka",
];

/// How one run of a song ended.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Ended {
    Whole,
    NotOpened,
    Failed,
}

/// Plays a song from a server with habits of its own, side by side with the file on
/// disk: the same things are done with both, and give the same. `honest` tells whether
/// the server's ways were all allowed ones.
fn song_run(seed: u64, honest: &mut bool) -> Ended {
    let mut dice = Dice::new(seed);
    let mut often = |n: usize, most: usize| match dice.one_in(n) {
        true => 1 + dice.below(most),
        false => 0,
    };
    let mut habits = Habits {
        parts: often(4, 60_000),
        cuts: often(3, 6),
        beheads: often(6, 8),
        whole: often(6, 6),
        elsewhere: often(6, 8),
        refuses: often(6, 8),
        chunks: often(4, 3),
        interim: often(4, 3),
        redirects: often(4, 3),
        wordless: often(4, 3),
        starred: often(6, 3),
        pieces: often(4, 4),
        changes_after: often(8, 6),
        no_ranges: false,
    };
    habits.no_ranges = dice.one_in(6);
    // (A file whose length is said nowhere cannot be sought in, and some kinds have to
    // be sought in to be opened.)
    *honest = !habits.no_ranges
        && !(habits.starred > 0 && (habits.chunks > 0 || habits.wordless > 0))
        && [
            habits.cuts,
            habits.beheads,
            habits.whole,
            habits.elsewhere,
            habits.refuses,
            habits.changes_after,
        ] == [0; 6];
    let name = SONGS[dice.below(SONGS.len())];
    let other = SONGS[dice.below(SONGS.len())];
    let in_memory = dice.one_in(2);
    let file = std::fs::read(fixture(name)).expect("fixture");
    // (The song that takes its place: another file, or the same with more in front.)
    let other = std::fs::read(fixture(other)).expect("fixture");
    let wild = Arc::new(Wild {
        dice: dice.next(),
        habits: habits.clone(),
        file,
        other,
        asked: Mutex::default(),
        named: AtomicBool::new(false),
        log: Mutex::default(),
    });
    let server = {
        let wild = wild.clone();
        HttpServer::start(move |request| wild.answer(request))
    };
    let what = || {
        format!(
            "seed {seed}: {name}, in memory {in_memory}, {habits:?}\n{}",
            wild.log.lock().unwrap().join("\n")
        )
    };
    let extension = name.rsplit('.').next().unwrap();
    let url = server.url(&format!("/song.{extension}"));
    let remote = match RemoteFile::open(&url) {
        Ok(remote) => remote,
        Err(error) => {
            eprintln!("not opened ({error}): {}", what());
            return Ended::NotOpened;
        }
    };
    let budget = Arc::new(Budget::new(if in_memory { 1 << 30 } else { 0 }));
    let mut remote = match TrackDecoder::open_remote_within(remote, &budget) {
        Ok((remote, _)) => remote,
        Err(error) => {
            eprintln!("not opened ({error}): {}", what());
            return Ended::NotOpened;
        }
    };
    let mut local = TrackDecoder::open(&fixture(name)).expect("the file opens");
    let frames = local.info().total_frames;
    let (mut here, mut there) = (Vec::new(), Vec::new());
    let mut heard = 0usize;
    // (As the player does it: a place is sought in a decoder that was just opened,
    // and a song that is sought in while it plays is opened anew.)
    let sought_to = dice
        .one_in(2)
        .then(|| dice.below(frames.unwrap_or(50_000) as usize) as u64);
    if let Some(to) = sought_to {
        local.seek(to).expect("the file is sought in");
        let sought = remote.seek(to).map_err(|error| error.to_string());
        wild.log
            .lock()
            .unwrap()
            .push(format!("  sought {to}: {sought:?}"));
        if sought.is_err() {
            return Ended::Failed;
        }
    }
    let carries_over = name.ends_with("opus") || name.contains("aac");
    // What the encoder put in front of the music and after it is told by another part
    // of the file, which cannot be looked at in every song that is read as it comes:
    // some milliseconds of silence more than the file has.
    let untrimmed = carries_over
        && (remote.info().has_gapless_info, remote.info().total_frames)
            != (local.info().has_gapless_info, local.info().total_frames);
    // And where nothing told how long the file is, another one in its place cannot be
    // told from it: it is played, if it is there from the first byte on.
    let another = habits.changes_after > 0 && !wild.named.load(Ordering::Acquire);
    if untrimmed || another {
        while let Ok(more) = remote.next(&mut there) {
            if !more {
                return Ended::Whole;
            }
        }
        return Ended::Failed;
    }
    loop {
        let more = local.next(&mut here).expect("the file decodes");
        match remote.next(&mut there) {
            Err(_) => return Ended::Failed,
            Ok(there_too) => assert_eq!(more, there_too, "after {heard}: {}", what()),
        }
        // (Opus and AAC sought in give the place to within what is not to be heard:
        // what their decoders carry over from before it depends on where the reader
        // came from.)
        let same = here == there
            || sought_to.is_some()
                && carries_over
                && here.len() == there.len()
                && here.iter().zip(&there).all(|(a, b)| (a - b).abs() < 0.01);
        if !same {
            eprintln!("{}", place_of(name, &here, &there));
        }
        assert!(
            same,
            "other sound after {heard} ({} and {} samples, the first other one {:?}): {}",
            here.len(),
            there.len(),
            here.iter().zip(&there).position(|(a, b)| a != b),
            what()
        );
        if !more {
            return Ended::Whole;
        }
        heard += here.len();
    }
}

/// Where in the song two stretches of sound are, for the report of a failure.
fn place_of(name: &str, here: &[f32], there: &[f32]) -> String {
    let mut whole = Vec::new();
    let mut block = Vec::new();
    let mut decoder = TrackDecoder::open(&fixture(name)).expect("the file opens");
    while decoder.next(&mut block).expect("the file decodes") {
        whole.extend_from_slice(&block);
    }
    let find = |piece: &[f32]| {
        let piece = &piece[..piece.len().min(200)];
        whole.windows(piece.len().max(1)).position(|at| at == piece)
    };
    format!(
        "the file is at sample {:?} of {}, the server's song at {:?}",
        find(here),
        whole.len(),
        find(there)
    )
}

#[test]
fn a_song_from_any_server_is_the_song_or_an_error() {
    let mut ends = HashMap::new();
    for seed in seeds(150) {
        let started = Instant::now();
        let (tx, rx) = std::sync::mpsc::channel();
        let run = std::thread::spawn(move || {
            let mut honest = false;
            let ended = song_run(seed, &mut honest);
            let _ = tx.send(());
            (ended, honest)
        });
        // (Nothing in a run waits for a clock: whatever takes this long, hangs.)
        if rx.recv_timeout(Duration::from_secs(60))
            == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        {
            panic!("seed {seed}: no end after {:?}", started.elapsed());
        }
        let (ended, honest) = run.join().unwrap_or_else(|_| panic!("seed {seed}"));
        assert!(
            ended == Ended::Whole || !honest,
            "seed {seed}: {ended:?}, and the server did nothing wrong"
        );
        *ends.entry(format!("{ended:?}")).or_insert(0) += 1;
    }
    eprintln!("{ends:?}");
}
