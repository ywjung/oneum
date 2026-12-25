//! Servers that do whatever servers have ever done, at random: what is heard of their
//! songs is the songs, or an error that is told; never other bytes, never a song that
//! is over in its middle, never a wait without an end.
//!
//! Every run is made from its seed. A longer search: `ONEUM_MODEL_SEEDS=5000`.
mod net_support;

use md5::{Digest as _, Md5};
use net_support::{HttpServer, Reply, Request, response};
use oneum::audio::decoder::TrackDecoder;
use oneum::audio::remote::RemoteFile;
use oneum::audio::source::Budget;
use oneum::net::http::{self, Access, Limits};
use oneum::net::{NetError, dav, upnp};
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

/// The bytes a path stands for (a server's view of what it is asked for).
fn unescaped(path: &str) -> Vec<u8> {
    let bytes = path.as_bytes();
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let escape = (bytes[at] == b'%')
            .then(|| path.get(at + 1..at + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        out.push(escape.unwrap_or(bytes[at]));
        at += if escape.is_some() { 3 } else { 1 };
    }
    out
}

/// A name such as people give their files, and such as nobody would.
fn a_name(dice: &mut Dice) -> String {
    const PIECES: [&str; 40] = [
        "a",
        "B",
        "song",
        "01",
        "2",
        "10",
        " ",
        "  ",
        "#",
        "?",
        "%",
        "%20",
        "%2F",
        "%41",
        "+",
        "&",
        "&amp;",
        "<",
        ">",
        "'",
        "\"",
        ";",
        ":",
        "=",
        "@",
        "[",
        "]",
        "\\",
        "|",
        "~",
        "é",
        "e\u{301}",
        "한글",
        "\u{1112}\u{1161}\u{11ab}",
        "🎵",
        "ß",
        "]]>",
        ".",
        ".flac",
        ",",
    ];
    loop {
        let name: String = (0..1 + dice.below(7))
            .map(|_| PIECES[dice.below(PIECES.len())])
            .collect();
        // (Hidden files are left out on purpose; "a " and " a" are names.)
        if !name.starts_with('.') && !name.trim().is_empty() {
            return name;
        }
    }
}

/// How one server writes the addresses in its listings.
#[derive(Debug, Clone)]
struct Hand {
    /// What it escapes: everything it may, or what it must.
    all: bool,
    lower_hex: bool,
    /// Leaves letters outside ASCII, or spaces, as they are.
    raw_letters: bool,
    raw_spaces: bool,
    /// What stands in front of the path.
    front: &'static str,
    prefix: &'static str,
    cdata: bool,
    numeric: bool,
    /// Its own folder: left out, first or last.
    own: usize,
    /// A folder's address ends with a slash.
    slash: bool,
    /// The path it knows itself by, if it is another than it is reached by.
    inside: Option<&'static str>,
    line_breaks: bool,
    shouts: bool,
}

impl Hand {
    fn random(dice: &mut Dice) -> Hand {
        Hand {
            all: dice.one_in(2),
            lower_hex: dice.one_in(3),
            raw_letters: dice.one_in(4),
            raw_spaces: dice.one_in(5),
            front: ["", "", "http://inside:8080", "https://nas.example", "//nas"][dice.below(5)],
            prefix: ["D:", "d:", "", "lp1:", "a-b.c:"][dice.below(5)],
            cdata: dice.one_in(4),
            numeric: dice.one_in(4),
            own: dice.below(3),
            slash: !dice.one_in(4),
            inside: dice.one_in(5).then_some("/volume1/shared folder"),
            line_breaks: dice.one_in(4),
            shouts: dice.one_in(6),
        }
    }

    fn step(&self, name: &str) -> String {
        let mut out = String::new();
        // (A space at the very end is escaped by all of them: nothing would tell it from
        // the white space around an address.)
        let trailing = name.trim_end().len();
        for (at, c) in name.char_indices() {
            let keep = c.is_ascii_alphanumeric()
                || "-_.~".contains(c)
                || !self.all && "!$&'()*+,;=:@[]|\\\"<>".contains(c)
                || self.raw_letters && !c.is_ascii()
                || self.raw_spaces && c == ' ' && at < trailing;
            if keep {
                out.push(c);
                continue;
            }
            for byte in c.to_string().bytes() {
                out.push_str(&match self.lower_hex {
                    true => format!("%{byte:02x}"),
                    false => format!("%{byte:02X}"),
                });
            }
        }
        out
    }

    fn text(&self, text: &str) -> String {
        if self.cdata {
            return format!("<![CDATA[{}]]>", text.replace("]]>", "]]]]><![CDATA[>"));
        }
        text.chars()
            .map(|c| match c {
                '&' if self.numeric => "&#38;".to_string(),
                '<' if self.numeric => "&#x3C;".to_string(),
                '&' => "&amp;".to_string(),
                '<' => "&lt;".to_string(),
                '>' => "&gt;".to_string(),
                c if self.numeric && !c.is_ascii() => format!("&#x{:X};", c as u32),
                c => c.to_string(),
            })
            .collect()
    }

    fn entry(&self, path: &str, folder: bool, size: Option<u64>) -> String {
        let p = self.prefix;
        let path = match folder && self.slash && !path.ends_with('/') {
            true => format!("{path}/"),
            false => path.to_string(),
        };
        let gap = if self.line_breaks { "\n    " } else { "" };
        let kind = match folder {
            true => format!("<{p}resourcetype><{p}collection/></{p}resourcetype>"),
            false => format!("<{p}resourcetype/>"),
        };
        let size = size.map_or(String::new(), |size| {
            format!("<{p}getcontentlength>{gap}{size}</{p}getcontentlength>")
        });
        format!(
            "{gap}<{p}response>{gap}<{p}href>{gap}{}{gap}</{p}href><!-- x --><{p}propstat><{p}prop>\
             {size}{kind}</{p}prop><{p}status>HTTP/1.1 200 OK</{p}status></{p}propstat>\
             <{p}propstat><{p}prop><{p}displayname/></{p}prop><{p}status>HTTP/1.1 404 Not Found\
             </{p}status></{p}propstat></{p}response>",
            self.text(&format!("{}{path}", self.front))
        )
    }

    /// The listing of the folder `steps` with `entries` in it.
    fn listing(&self, steps: &[String], entries: &[(String, bool, Option<u64>)]) -> String {
        let p = self.prefix;
        let mut own = match self.inside {
            Some(inside) => inside
                .split('/')
                .skip(1)
                .map(|step| self.step(step))
                .collect(),
            None => Vec::new(),
        };
        // (The last step of the way is the folder's own name in both.)
        let from = if self.inside.is_some() {
            steps.len() - 1
        } else {
            0
        };
        own.extend(steps[from..].iter().map(|step| match self.shouts {
            true => self.step(&step.to_ascii_uppercase()),
            false => self.step(step),
        }));
        let folder = format!("/{}", own.join("/"));
        let mut all: Vec<String> = entries
            .iter()
            .map(|(name, is_folder, size)| {
                self.entry(&format!("{folder}/{}", self.step(name)), *is_folder, *size)
            })
            .collect();
        match self.own {
            0 => all.insert(0, self.entry(&folder, true, None)),
            1 => all.push(self.entry(&folder, true, None)),
            _ => {}
        }
        let namespace = match p.trim_end_matches(':') {
            "" => "xmlns=\"DAV:\"".to_string(),
            prefix => format!("xmlns:{prefix}='DAV:'"),
        };
        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<{p}multistatus {namespace}>{}</{p}multistatus>\n",
            all.concat()
        )
    }
}

impl Hand {
    /// A list of a media server. The lines a server puts in between, the prefixes and
    /// the spelling of what must be escaped are the hand's.
    fn didl(&self, kept: &[Kept], base: &str, nameless: bool) -> String {
        let gap = if self.line_breaks { "\n  " } else { "" };
        let quoted = |text: &str| {
            let text = text.replace('&', "&amp;").replace('<', "&lt;");
            match self.raw_letters {
                true => format!("\"{}\"", text.replace('"', "&quot;")),
                false => format!("'{}'", text.replace('\'', "&#39;")),
            }
        };
        let one = |kept: &Kept| {
            let id = quoted(&kept.id);
            let title = format!("<dc:title>{}</dc:title>", self.text(&kept.title));
            let Some(song) = &kept.song else {
                return format!(
                    "{gap}<container id={id} parentID=\"0\">{gap}{title}\
                     <upnp:class>object.container</upnp:class></container>"
                );
            };
            let field = |name: &str, text: Option<String>| {
                text.map_or(String::new(), |text| {
                    format!("{gap}<upnp:{name}>{}</upnp:{name}>", self.text(&text))
                })
            };
            let steps: Vec<String> = song.path.split('/').map(|step| self.step(step)).collect();
            let place: u64 = kept.id.rsplit('/').next().unwrap().parse().unwrap();
            format!(
                "{gap}<item id={id} restricted=\"1\">{title}{}{}{}\
                 <upnp:class>object.item.audioItem.musicTrack</upnp:class>\
                 <!-- {gap} --><res protocolInfo=\"http-get:*:audio/flac:*\" size=\"{place}\" \
                 duration=\"0:01:01.500\">{gap}{}{gap}</res></item>",
                field("artist", song.artist.clone()),
                field("album", song.album.clone()),
                field("originalTrackNumber", song.number.map(|n| n.to_string())),
                self.text(&format!("{base}{}", steps.join("/")))
            )
        };
        let list: String = kept.iter().map(one).collect();
        let names = match nameless {
            true => "",
            false => " xmlns:dc=\"http://purl.org/dc/elements/1.1/\"",
        };
        format!("<DIDL-Lite{names}>{list}{gap}</DIDL-Lite>")
    }
}

/// However a server writes what is in a folder: the names are the files' names, and
/// at the address of each it is asked for that very file.
#[test]
fn a_folder_is_what_it_is_however_its_server_writes_it() {
    for seed in seeds(300) {
        let mut dice = Dice::new(seed);
        let steps: Vec<String> = (0..1 + dice.below(3)).map(|_| a_name(&mut dice)).collect();
        let mut hand = Hand::random(&mut dice);
        let mut entries: Vec<(String, bool, Option<u64>)> = Vec::new();
        for _ in 0..dice.below(12) {
            let name = a_name(&mut dice);
            // (What a folder holds has names that differ.)
            if entries.iter().all(|(other, ..)| *other != name) {
                let folder = dice.one_in(3);
                let size = (!folder && !dice.one_in(4)).then(|| dice.next() >> dice.below(64));
                entries.push((name, folder, size));
            }
        }
        if hand.inside.is_some() && hand.own == 2 {
            // (Then nothing says what the folder is called there.)
            hand.own = 0;
        }
        let body = hand.listing(&steps, &entries);
        let answer = body.clone();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        let server = HttpServer::start(move |request| {
            log.lock()
                .unwrap()
                .push((request.method.clone(), request.path.clone()));
            Reply::Bytes(match request.method.as_str() {
                "PROPFIND" => response(207, "Multi-Status", &[], answer.as_bytes()),
                _ => response(200, "OK", &[], b"x"),
            })
        });
        // (As the listener's own app wrote it when the folder was chosen: escaped.)
        let ours = Hand {
            all: true,
            raw_letters: false,
            raw_spaces: false,
            ..Hand::random(&mut dice)
        };
        let way: Vec<String> = steps.iter().map(|step| ours.step(step)).collect();
        let url = server.url(&format!("/{}/", way.join("/")));
        let what = || format!("seed {seed}: {hand:?}\n{url}\n{body}");
        let found = dav::list(&url, &Access::default())
            .unwrap_or_else(|error| panic!("{error}: {}", what()));
        let mut got: Vec<_> = found
            .iter()
            .map(|entry| (entry.name.clone(), entry.folder, entry.size))
            .collect();
        got.sort();
        entries.sort();
        assert!(got == entries, "{got:?}\nand not\n{entries:?}\n{}", what());
        for entry in &found {
            http::get_web(&entry.url, &Limits::new(10), &Access::default())
                .unwrap_or_else(|error| panic!("{}: {error}: {}", entry.url, what()));
            let path = asked.lock().unwrap().last().unwrap().1.clone();
            let mut steps = steps.clone();
            if hand.shouts && hand.inside.is_none() {
                steps = steps.iter().map(|step| step.to_ascii_uppercase()).collect();
            }
            let end = if entry.folder { "/" } else { "" };
            let expected = format!("/{}/{}{end}", steps.join("/"), entry.name);
            assert_eq!(
                String::from_utf8_lossy(&unescaped(&path)),
                expected,
                "{}",
                what()
            );
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hashed(algorithm: &str, text: &str) -> String {
    match algorithm {
        "SHA-256" => hex(ring::digest::digest(&ring::digest::SHA256, text.as_bytes()).as_ref()),
        _ => hex(&Md5::digest(text.as_bytes())),
    }
}

/// `name=value` and `name="va\"lue"` after a scheme's name, read by the letter.
fn parameters(text: &str) -> HashMap<String, String> {
    let mut found = HashMap::new();
    let mut chars = text.chars().peekable();
    while chars.peek().is_some() {
        let name: String = chars.by_ref().take_while(|c| *c != '=').collect();
        let mut value = String::new();
        if chars.next_if_eq(&'"').is_some() {
            while let Some(c) = chars.next() {
                match c {
                    '\\' => value.extend(chars.next()),
                    '"' => break,
                    c => value.push(c),
                }
            }
            chars.by_ref().find(|c| *c == ',');
        } else {
            value = chars.by_ref().take_while(|c| *c != ',').collect();
        }
        found.insert(name.trim().to_string(), value);
    }
    found
}

/// A door that lets one name in, by the ways of [RFC 7616], and counts who failed.
///
/// [RFC 7616]: https://www.rfc-editor.org/rfc/rfc7616
struct Door {
    user: String,
    word: String,
    realm: String,
    /// What it offers: the algorithm and the kinds of protection it names.
    offers: Vec<(&'static str, Option<&'static str>)>,
    /// Offers these beside them.
    others: Vec<&'static str>,
    in_one_header: bool,
    /// A question is good for so many answers; it then says that it is `stale`, or
    /// says nothing of it.
    good_for: u32,
    says_stale: bool,
    nonce: u32,
    answered: u32,
    last_count: u32,
    failed: usize,
    let_in: usize,
}

impl Door {
    fn nonce(&self) -> String {
        format!("n{}==,\"{}", self.nonce, self.realm.len())
    }

    /// `Ok` for who may come in, or the question that is asked.
    fn knock(&mut self, request: &Request) -> Result<(), Vec<u8>> {
        let mut stale = false;
        if let Some(given) = request.header("authorization") {
            let given = parameters(given.strip_prefix("Digest ").expect("only a Digest answer"));
            let get = |name: &str| given.get(name).map_or("", String::as_str);
            if get("nonce") != self.nonce() || self.answered >= self.good_for {
                stale = true;
                self.nonce += u32::from(self.answered >= self.good_for);
                self.answered = 0;
                self.last_count = 0;
            } else {
                let algorithm = get("algorithm");
                let hash = |text: &str| hashed(algorithm, text);
                let (_, qop) = self
                    .offers
                    .iter()
                    .find(|(name, _)| *name == algorithm)
                    .expect("one of the ways that were offered");
                let ha1 = hash(&format!("{}:{}:{}", self.user, self.realm, self.word));
                let ha2 = hash(&format!("{}:{}", request.method, request.path));
                let middle = match qop {
                    None => String::new(),
                    Some(_) => {
                        let count = u32::from_str_radix(get("nc"), 16).expect("a count");
                        assert!(count > self.last_count, "an answer that was given before");
                        self.last_count = count;
                        assert_eq!(get("qop"), "auth");
                        assert!(!get("cnonce").is_empty());
                        format!("{}:{}:auth:", get("nc"), get("cnonce"))
                    }
                };
                assert_eq!(get("uri"), request.path);
                assert_eq!(get("realm"), self.realm);
                assert_eq!(get("opaque"), "op/aque");
                if get("username") == self.user
                    && get("response") == hash(&format!("{ha1}:{}:{middle}{ha2}", self.nonce()))
                {
                    self.answered += 1;
                    self.let_in += 1;
                    return Ok(());
                }
                self.failed += 1;
            }
        }
        let quoted = |text: &str| text.replace('\\', "\\\\").replace('"', "\\\"");
        let mut questions: Vec<String> = self.others.iter().map(|text| text.to_string()).collect();
        for (at, (algorithm, qop)) in self.offers.iter().enumerate() {
            let mut text = format!(
                "Digest realm=\"{}\", nonce=\"{}\",opaque=\"op/aque\"",
                quoted(&self.realm),
                quoted(&self.nonce())
            );
            if let Some(qop) = qop {
                text.push_str(&format!(" , qop=\"{qop}\""));
            }
            // (MD5 is meant where nothing is said.)
            if *algorithm != "MD5" || at % 2 == 0 {
                text.push_str(&format!(", algorithm={algorithm}"));
            }
            if stale && self.says_stale {
                text.push_str(", stale=TRUE");
            }
            questions.insert(questions.len() / 2, text);
        }
        if self.in_one_header {
            questions = vec![questions.join(", ")];
        }
        let headers: Vec<(&str, &str)> = questions
            .iter()
            .map(|question| ("WWW-Authenticate", question.as_str()))
            .collect();
        Err(response(401, "Unauthorized", &headers, b"who?"))
    }
}

/// Whoever has the right name and password gets in, whatever a server asks and
/// however often it asks anew; a wrong password is given to it a few times at most,
/// also one that was right until a moment ago; and nobody else is ever told anything.
#[test]
fn a_password_opens_its_door_and_is_shown_to_no_other() {
    const WORDS: [&str; 7] = ["a", "\"", "\\", ",", " ", "비밀", "=:%"];
    for seed in seeds(200) {
        let mut dice = Dice::new(seed);
        let mut text =
            |n: usize| -> String { (0..n).map(|_| WORDS[dice.below(WORDS.len())]).collect() };
        // (A name of its own for every run: what became of a password is remembered
        // for as long as the program runs.)
        let (user, word, realm) = (format!("u{seed}{}", text(2)), text(4), text(3));
        let changed_word = format!("{word}!");
        let mut offers = Vec::new();
        for algorithm in ["MD5", "SHA-256", "MD5-sess", "SHA-512-256"] {
            if dice.one_in(2) {
                let qop = [None, Some("auth"), Some("auth-int,auth"), Some("auth-int")];
                offers.push((algorithm, qop[dice.below(4)]));
            }
        }
        if dice.one_in(2) {
            offers.reverse();
        }
        let usable = offers.iter().any(|(algorithm, qop)| {
            matches!(*algorithm, "MD5" | "SHA-256") && *qop != Some("auth-int")
        });
        let others = [
            "Negotiate",
            "Basic realm=\"x, y\"",
            "Bearer realm=\"b\", scope=\"a b\"",
        ];
        let others: Vec<_> = others.into_iter().filter(|_| dice.one_in(3)).collect();
        let basic = others.iter().any(|other| other.starts_with("Basic"));
        let door = Arc::new(Mutex::new(Door {
            user: user.clone(),
            word: word.clone(),
            realm,
            offers,
            others,
            in_one_header: dice.one_in(2),
            good_for: [1, 2, 5, 1000][dice.below(4)],
            says_stale: dice.one_in(2),
            nonce: seed as u32,
            answered: 0,
            last_count: 0,
            failed: 0,
            let_in: 0,
        }));
        let stranger = HttpServer::start(|request| {
            assert!(request.header("authorization").is_none());
            Reply::Bytes(response(200, "OK", &[], b"stranger"))
        });
        let away = stranger.url("/x");
        let theirs = door.clone();
        let server = HttpServer::start(move |request| {
            if let Some(rest) = request.path.strip_prefix("/away") {
                let to = format!("{away}{rest}");
                return Reply::Bytes(response(302, "Found", &[("Location", &to)], b""));
            }
            let mut door = theirs.lock().unwrap_or_else(|p| p.into_inner());
            Reply::Bytes(match door.knock(request) {
                Ok(()) => match request.path.strip_prefix("/moved") {
                    Some(rest) => {
                        response(307, "Moved", &[("Location", &format!("/b{rest}"))], b"")
                    }
                    None => response(200, "OK", &[], b"inside"),
                },
                Err(question) => question,
            })
        });
        let what = || {
            let door = door.lock().unwrap_or_else(|p| p.into_inner());
            format!(
                "seed {seed}: {:?} {:?} in one header {}, good for {}, says stale {}, failed {}",
                door.offers,
                door.others,
                door.in_one_header,
                door.good_for,
                door.says_stale,
                door.failed
            )
        };
        let mut n = 0;
        let mut ask = |word: &str, fresh: bool, ways: usize, dice: &mut Dice| {
            n += 1;
            let path = ["/a", "/moved", "/a%20b?q=", "/away"][dice.below(ways)];
            let access = Access {
                account: Some((&user, word)),
                pinned: None,
                fresh,
            };
            let url = server.url(&format!("{path}{n}"));
            (path, http::get_web(&url, &Limits::new(100), &access))
        };
        let mut held = 0;
        for (word, right) in [(&changed_word, false), (&word, true)] {
            for _ in 0..1 + dice.below(8) {
                let (path, answer) = ask(word, false, 4, &mut dice);
                match (path, answer) {
                    ("/away", answer) => assert_eq!(answer.unwrap(), b"stranger"),
                    (_, Ok(inside)) => assert!(right && usable && inside == b"inside"),
                    (_, Err(NetError::Status(401))) => {
                        assert!(!(right && usable), "not let in: {}", what());
                    }
                    (_, Err(NetError::PasswordInTheOpen)) => {
                        assert!(basic && !usable, "{}", what());
                    }
                    (_, Err(error)) => panic!("{error}: {}", what()),
                }
            }
            let failed = door.lock().unwrap().failed;
            assert!(failed <= 1, "a wrong password given again: {}", what());
            held = failed;
        }
        // The password is changed at the server. (Asked for what is behind the door: an
        // address that anybody may have says that the password was taken.)
        door.lock().unwrap().word = changed_word.clone();
        for _ in 0..12 {
            let (_, answer) = ask(&word, false, 3, &mut dice);
            assert!(answer.is_err(), "{}", what());
        }
        let failed = door.lock().unwrap().failed - held;
        assert!(failed <= 4, "an old password given again: {}", what());
        // And told to the app: it is taken at once.
        if usable {
            for fresh in [true, false, false, false] {
                let (_, answer) = ask(&changed_word, fresh, 4, &mut dice);
                assert!(answer.is_ok(), "{answer:?}: {}", what());
            }
        }
    }
}

/// What a media server has: a folder's name, or a song with what is told of it.
#[derive(Debug, Clone, PartialEq)]
struct Kept {
    id: String,
    title: String,
    /// `None`: a folder.
    song: Option<Told>,
}

#[derive(Debug, Clone, PartialEq)]
struct Told {
    artist: Option<String>,
    album: Option<String>,
    number: Option<u32>,
    /// Where the file is on the server, as it is called there.
    path: String,
}

/// However a media server writes a folder, in pages of whatever size, and whatever it
/// says of how many there are: every entry is there once, in the server's order, with
/// its own words and address.
#[test]
fn a_media_servers_folder_is_read_whole_however_it_is_written() {
    for seed in seeds(200) {
        let mut dice = Dice::new(seed);
        let hand = Hand::random(&mut dice);
        let count = [0, 1, dice.below(9), dice.below(700)][dice.below(4)];
        let words = |dice: &mut Dice| a_name(dice).trim().to_string();
        let kept: Vec<Kept> = (0..count)
            .map(|n| Kept {
                // (Told apart by the number; a server may use any text.)
                id: format!("{}/{n}", words(&mut dice)),
                title: words(&mut dice),
                song: (!dice.one_in(4)).then(|| {
                    let mut maybe = || Some(words(&mut dice)).filter(|text| !text.is_empty());
                    let (artist, album) = (maybe(), maybe().filter(|_| n % 3 > 0));
                    let number = (n % 4 > 0).then_some(n as u32 + 1);
                    Told {
                        artist,
                        album,
                        number,
                        path: format!("/media/{n}/{}", a_name(&mut dice)),
                    }
                }),
            })
            .collect();
        let at_once = [1 + dice.below(5), 1 + dice.below(300), 1000][dice.below(3)];
        let at_once = at_once.max(count / 20);
        // How many it says there are, and how many it says it sent.
        let total = [Some(count), Some(count), Some(0), None, Some(count + 7)][dice.below(5)];
        let sent_right = dice.below(3);
        let relative = dice.one_in(2);
        let nameless = dice.one_in(4);
        let as_cdata = dice.one_in(3);
        let asked = Arc::new(Mutex::new(Vec::new()));
        let port = Arc::new(Mutex::new(String::new()));
        let server = {
            let (kept, hand) = (kept.clone(), hand.clone());
            let (asked, port) = (asked.clone(), port.clone());
            HttpServer::start(move |request| {
                if request.method == "GET" {
                    asked.lock().unwrap().push(request.path.clone());
                    return Reply::Bytes(response(200, "OK", &[], b"x"));
                }
                let body = String::from_utf8(request.body.clone()).unwrap();
                let number = |name: &str| -> usize {
                    let (_, rest) = body.split_once(&format!("<{name}>")).unwrap();
                    rest.split_once('<').unwrap().0.parse().unwrap()
                };
                let from = number("StartingIndex").min(kept.len());
                let to = (from + number("RequestedCount").min(at_once)).min(kept.len());
                let base = match relative {
                    true => String::new(),
                    false => port.lock().unwrap().clone(),
                };
                let didl = hand.didl(&kept[from..to], &base, nameless);
                let result = match as_cdata {
                    true => format!("<![CDATA[{}]]>", didl.replace("]]>", "]]]]><![CDATA[>")),
                    false => didl.replace('&', "&amp;").replace('<', "&lt;"),
                };
                let sent = match sent_right {
                    0 => String::new(),
                    1 => format!("<NumberReturned>{}</NumberReturned>", to - from),
                    _ => format!("<NumberReturned>{}</NumberReturned>", to - from + 3),
                };
                let total = total.map_or(String::new(), |total| {
                    format!("<TotalMatches>{total}</TotalMatches>")
                });
                let answer = format!(
                    "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"x\"><s:Body>\
                     <u:BrowseResponse xmlns:u=\"y\"><Result>{result}</Result>{sent}{total}\
                     <UpdateID>1</UpdateID></u:BrowseResponse></s:Body></s:Envelope>"
                );
                Reply::Bytes(response(200, "OK", &[], answer.as_bytes()))
            })
        };
        *port.lock().unwrap() = server.url("");
        let media = upnp::Server {
            udn: "uuid:x".into(),
            name: "x".into(),
            location: server.url("/desc.xml"),
            control_url: server.url("/ctl/ContentDir"),
        };
        let what = format!("seed {seed}: {hand:?}, {at_once} at once, {total:?} of {count}");
        let mut got = Vec::new();
        let mut last = None;
        upnp::browse_all(&media, "0", 100_000, |page, rest| {
            let page = page.unwrap_or_else(|error| panic!("{error}: {what}"));
            assert!(!page.unread, "{what}");
            got.extend(page.entries);
            last = Some(rest);
            true
        });
        assert_eq!(last, Some(upnp::Rest::Nothing), "{what}");
        assert_eq!(got.len(), kept.len(), "{what}");
        for (n, (entry, kept)) in got.iter().zip(&kept).enumerate() {
            let song = match entry {
                upnp::Entry::Folder(folder) => {
                    let read = (&folder.id, &folder.title, None::<()>);
                    assert_eq!(read, (&kept.id, &kept.title, None), "{what}");
                    assert!(kept.song.is_none(), "{what}");
                    continue;
                }
                upnp::Entry::Item(item) => item,
            };
            let told = kept.song.as_ref().expect("a song");
            assert_eq!((&song.id, &song.title), (&kept.id, &kept.title), "{what}");
            assert_eq!(
                (&song.artist, &song.album),
                (&told.artist, &told.album),
                "{what}"
            );
            assert_eq!(song.track_number, told.number, "{what}");
            assert!(song.audio, "{what}");
            let file = upnp::best_resource(song).unwrap_or_else(|| panic!("{song:?}: {what}"));
            assert_eq!(
                (file.size, file.duration_ms),
                (Some(n as u64), Some(61_500))
            );
            if n % 40 == 0 {
                asked.lock().unwrap().clear();
                http::get_web(&file.url, &Limits::new(10), &Access::default())
                    .unwrap_or_else(|error| panic!("{}: {error}: {what}", file.url));
                let asked = asked.lock().unwrap();
                assert_eq!(
                    unescaped(&asked[0]),
                    told.path.as_bytes(),
                    "{}: {what}",
                    file.url
                );
            }
        }
    }
}
