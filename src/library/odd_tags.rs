//! Tags as other programs really wrote them: with values, sizes and encodings the rules
//! do not allow. What can be read of such a tag is read, and one value that cannot be
//! does not take the others with it.

use super::tags::{FileTags, read_tags};
use std::path::PathBuf;

/// A number as ID3v2 keeps the size of a tag: seven bits in each byte.
fn syncsafe(n: usize) -> [u8; 4] {
    [21, 14, 7, 0].map(|shift| (n >> shift) as u8 & 0x7F)
}

/// One frame of an ID3v2.4 tag.
fn frame4(id: &str, content: &[u8]) -> Vec<u8> {
    [id.as_bytes(), &syncsafe(content.len()), &[0, 0], content].concat()
}

/// One frame of an ID3v2.3 tag, whose size is a plain number.
fn frame3(id: &str, content: &[u8]) -> Vec<u8> {
    let size = (content.len() as u32).to_be_bytes();
    [id.as_bytes(), &size, &[0, 0], content].concat()
}

/// A text value: the byte that names its encoding, and its bytes.
fn latin1(text: &str) -> Vec<u8> {
    [&[0], text.as_bytes()].concat()
}

fn utf8(text: &str) -> Vec<u8> {
    [&[3], text.as_bytes()].concat()
}

/// UTF-16 with the lower byte first, after `mark`.
fn utf16(mark: &[u8], text: &str) -> Vec<u8> {
    let bytes = text.encode_utf16().flat_map(u16::to_le_bytes);
    [1].into_iter()
        .chain(mark.iter().copied())
        .chain(bytes)
        .collect()
}

/// A whole ID3v2 tag. `flags` are those of its head, `extended` is what stands before
/// its frames.
fn id3v2(version: u8, flags: u8, extended: &[u8], frames: &[Vec<u8>]) -> Vec<u8> {
    let body = [extended, &frames.concat()].concat();
    [
        b"ID3",
        &[version, 0, flags][..],
        &syncsafe(body.len()),
        &body,
    ]
    .concat()
}

fn fixture(name: &str) -> Vec<u8> {
    let path = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures")).join(name);
    std::fs::read(path).expect("fixture")
}

/// What the library reads of `bytes` as a file of that kind, named "file".
fn read_as(extension: &str, bytes: &[u8]) -> FileTags {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("file").with_extension(extension);
    std::fs::write(&path, bytes).expect("write");
    read_tags(&path, true).expect("the file is a song")
}

/// What is read of an MP3 that begins with `tag` and ends with `end`.
fn mp3(tag: &[u8], end: &[u8]) -> FileTags {
    // (The fixture's own tag is 34 bytes long, behind a head of 10.)
    let fixture = fixture("gap_a.mp3");
    let read = read_as("mp3", &[tag, &fixture[44..], end].concat());
    assert!(read.duration_ms > 900, "{} ms", read.duration_ms);
    read
}

/// The title and the artist of an ID3v2.4 tag that has `odd` between them.
fn around(odd: Vec<u8>) -> (String, String) {
    let frames = [
        frame4("TIT2", &utf8("제목")),
        odd,
        frame4("TPE1", &utf8("가수")),
    ];
    let read = mp3(&id3v2(4, 0, &[], &frames), &[]);
    (read.title, read.artist)
}

#[test]
fn a_value_that_cannot_be_read_does_not_take_the_others_with_it() {
    let both = ("제목".to_string(), "가수".to_string());
    for (what, odd) in [
        ("a date in words", frame4("TDRC", &utf8("April 2017"))),
        ("an unknown encoding", frame4("TALB", b"\x07Album")),
        ("a picture cut off", frame4("APIC", b"\0image/png")),
        ("a rating of nothing", frame4("POPM", b"x")),
        ("a compressed one", {
            let mut frame = frame4("TALB", b"\0\0\0\x05xxxx");
            frame[9] = 0x09;
            frame
        }),
    ] {
        assert_eq!(around(odd), both, "{what}");
    }
}

#[test]
fn utf_16_is_read_without_its_mark_and_with_a_byte_too_many() {
    let title = |content: &[u8]| mp3(&id3v2(3, 0, &[], &[frame3("TIT2", content)]), &[]).title;
    assert_eq!(title(&utf16(b"\xFF\xFE", "제목")), "제목");
    assert_eq!(title(&utf16(b"", "Title")), "Title");
    assert_eq!(title(&utf16(b"", "제목 하나")), "제목 하나");
    // The higher byte first, without a mark to say so.
    assert_eq!(title(b"\x01\0T\0i\0t\0l\0e"), "Title");
    let odd = [utf16(b"\xFF\xFE", "제목"), vec![0]].concat();
    assert_eq!(title(&odd), "제목");
}

#[test]
fn a_date_is_found_in_the_forms_people_write_it_in() {
    for (date, year) in [
        ("2017", Some(2017)),
        ("2017-04-21T10:00:00Z", Some(2017)),
        ("20170421", Some(2017)),
        ("201704", Some(2017)),
        ("21/04/2017", Some(2017)),
        ("21042017", Some(2017)),
        ("April 2017", Some(2017)),
        ("\u{A9}2003 Label", Some(2003)),
        ("04-21-17", None),
        ("0000", None),
        ("12345678", None),
        ("99999999", None),
    ] {
        let tag = id3v2(4, 0, &[], &[frame4("TDRC", &utf8(date))]);
        assert_eq!(mp3(&tag, &[]).year, year, "ID3v2.4 {date}");
        let flac = flac(&[format!("DATE={date}").as_bytes()]);
        assert_eq!(read_as("flac", &flac).year, year, "FLAC {date}");
    }
    // The older tag has a year of four digits, and some wrote a whole date there.
    for date in ["2010", "2010-04-21"] {
        let tag = id3v2(3, 0, &[], &[frame3("TYER", &latin1(date))]);
        assert_eq!(mp3(&tag, &[]).year, Some(2010), "ID3v2.3 {date}");
    }
}

#[test]
fn a_track_number_is_found_in_the_forms_people_write_it_in() {
    for (number, track, disc) in [
        ("3/12", Some(3), None),
        ("007", Some(7), None),
        ("12 of 20", Some(12), None),
        // The disc and the track in one.
        ("1-05", Some(5), Some(1)),
        ("2-11/14", Some(11), Some(2)),
        ("A1", None, None),
        ("/12", None, None),
        ("0", None, None),
        ("99999999999", None, None),
    ] {
        let tag = id3v2(4, 0, &[], &[frame4("TRCK", &utf8(number))]);
        let read = mp3(&tag, &[]);
        assert_eq!((read.track_no, read.disc_no), (track, disc), "MP3 {number}");
        let read = read_as("flac", &flac(&[format!("TRACKNUMBER={number}").as_bytes()]));
        assert_eq!(
            (read.track_no, read.disc_no),
            (track, disc),
            "FLAC {number}"
        );
    }
    // A disc number the tag gives by itself is the one that counts.
    let frames = [
        frame4("TRCK", &utf8("1-05")),
        frame4("TPOS", &utf8("3 of 4")),
    ];
    let read = mp3(&id3v2(4, 0, &[], &frames), &[]);
    assert_eq!((read.track_no, read.disc_no), (Some(5), Some(3)));
}

#[test]
fn the_tag_behind_an_extended_head_is_read() {
    let frames3 = [
        frame3("TIT2", &latin1("Title")),
        frame3("TPE1", &latin1("Artist")),
    ];
    let names = |tag: &[u8]| {
        let read = mp3(tag, &[]);
        (read.title, read.artist)
    };
    let both = ("Title".to_string(), "Artist".to_string());
    // ID3v2.3: its size, which leaves out itself; two bytes of flags; the padding; and
    // a checksum if the first flag is set.
    let plain = b"\0\0\0\x06\0\0\0\0\0\0";
    let checked = b"\0\0\0\x0A\x80\0\0\0\0\0\x12\x34\x56\x78";
    assert_eq!(names(&id3v2(3, 0x40, plain, &frames3)), both);
    assert_eq!(names(&id3v2(3, 0x40, checked, &frames3)), both);
    // The same in a tag in which a zero is put behind every byte of ones.
    let marked = b"\0\0\0\x0A\x80\0\0\0\0\0\xFF\0\xE0\x56\x78";
    assert_eq!(names(&id3v2(3, 0xC0, marked, &frames3)), both);
    // ID3v2.4: its size with itself, the number of bytes with flags, the flags, and
    // what they announce.
    let frames4 = [
        frame4("TIT2", &latin1("Title")),
        frame4("TPE1", &latin1("Artist")),
    ];
    let plain = b"\0\0\0\x06\x01\0";
    let update = b"\0\0\0\x07\x01\x40\0";
    let checked = b"\0\0\0\x0C\x01\x20\x05\0\x01\x02\x03\x04";
    assert_eq!(names(&id3v2(4, 0x40, plain, &frames4)), both);
    assert_eq!(names(&id3v2(4, 0x40, update, &frames4)), both);
    assert_eq!(names(&id3v2(4, 0x40, checked, &frames4)), both);
}

/// iTunes wrote ID3v2.4 tags for years with the sizes of ID3v2.3: the same up to 127
/// bytes, and wrong for every longer value and picture.
#[test]
fn an_id3v2_4_tag_with_plain_sizes_is_read() {
    let long = "가".repeat(60);
    let picture = |size: usize| {
        let head = b"\0image/png\0\x03\0";
        [&head[..], &vec![0x55; size - head.len()]].concat()
    };
    for size in [100, 128, 200, 300, 20_000, 70_000] {
        let frames = [
            frame3("TIT2", &utf8(&long)),
            frame3("APIC", &picture(size)),
            frame3("TPE1", &utf8("가수")),
        ];
        let mut tag = id3v2(4, 0, &[], &frames);
        let read = mp3(&tag, &[]);
        assert_eq!((read.title, read.artist.as_str()), (long.clone(), "가수"));
        assert!(read.picture.is_some(), "{size}");
        // The same with padding behind the frames.
        let body = [&tag[10..], &[0; 500]].concat();
        tag = [b"ID3\x04\0\0", &syncsafe(body.len())[..], &body].concat();
        assert_eq!(mp3(&tag, &[]).artist, "가수", "{size}");
        // And as it is meant to be.
        let frames = [
            frame4("TIT2", &utf8(&long)),
            frame4("APIC", &picture(size)),
            frame4("TPE1", &utf8("가수")),
        ];
        assert_eq!(
            mp3(&id3v2(4, 0, &[], &frames), &[]).artist,
            "가수",
            "{size}"
        );
    }
}

/// A FLAC with these comments.
fn flac(comments: &[&[u8]]) -> Vec<u8> {
    let file = fixture("gap_a.flac");
    let mut block = [0; 8].to_vec();
    block[4..].copy_from_slice(&(comments.len() as u32).to_le_bytes());
    for comment in comments {
        block.extend((comment.len() as u32).to_le_bytes());
        block.extend(*comment);
    }
    // The first block says how the audio is; the file's others are left away.
    let mut out = file[..42].to_vec();
    out[4] &= 0x7F;
    out.push(0x84);
    out.extend(&(block.len() as u32).to_be_bytes()[1..]);
    out.extend(&block);
    let mut at = 4;
    loop {
        let size = u32::from_be_bytes([0, file[at + 1], file[at + 2], file[at + 3]]) as usize;
        let last = file[at] & 0x80 != 0;
        at += 4 + size;
        if last {
            break;
        }
    }
    out.extend(&file[at..]);
    out
}

/// UTF-8 that a program cut at some number of bytes, or that is damaged at one place, is
/// not taken for text of another kind.
#[test]
fn utf_8_that_is_cut_or_damaged_is_still_utf_8() {
    let title = |bytes: &[u8]| {
        let comment = [&b"TITLE="[..], bytes].concat();
        read_as("flac", &flac(&[&comment])).title
    };
    assert_eq!(title(&"제목".as_bytes()[..5]), "제");
    assert_eq!(title(&"Édith".as_bytes()[..6]), "Édith");
    assert_eq!(title(&"École d'été".as_bytes()[..12]), "École d'ét");
    assert_eq!(title(b"\xEC\xA0\x9C\xFF\xEB\xAA\xA9"), "제\u{FFFD}목");
}

/// "제목" and "가수" in the old Korean code page.
#[cfg(any(target_os = "macos", windows))]
const TITLE: &[u8] = b"\xC1\xA6\xB8\xF1";
#[cfg(any(target_os = "macos", windows))]
const ARTIST: &[u8] = b"\xB0\xA1\xBC\xF6";

/// Text of the old code pages stands also in tags that ought to be UTF-8.
#[cfg(any(target_os = "macos", windows))]
#[test]
fn old_text_is_read_in_every_kind_of_tag() {
    let names = |read: FileTags| (read.title, read.artist);
    let both = ("제목".to_string(), "가수".to_string());

    let comments = [&b"TITLE="[..], TITLE].concat();
    let artist = [&b"ARTIST="[..], ARTIST].concat();
    let read = read_as("flac", &flac(&[&comments, &artist]));
    assert_eq!(names(read), both, "FLAC");

    let frames = [
        frame4("TIT2", &[&[3], TITLE].concat()),
        frame4("TPE1", &[&[3], ARTIST].concat()),
    ];
    assert_eq!(names(mp3(&id3v2(4, 0, &[], &frames), &[])), both, "ID3v2");

    let item = |key: &str, value: &[u8]| {
        let head = [(value.len() as u32).to_le_bytes(), [0; 4]].concat();
        [&head, key.as_bytes(), &[0], value].concat()
    };
    let items = [item("Title", TITLE), item("Artist", ARTIST)].concat();
    let end = |flags: u32| {
        let numbers = [2000, items.len() as u32 + 32, 2, flags].map(u32::to_le_bytes);
        [b"APETAGEX", &numbers.concat()[..], &[0; 8]].concat()
    };
    let ape = [end(0xA000_0000), items.clone(), end(0x8000_0000)].concat();
    assert_eq!(names(mp3(&[], &ape)), both, "APE");

    // A WAV, whose length stands in its head; the names are at its end.
    let info = |key: &str, value: &[u8]| {
        let size = (value.len() as u32).to_le_bytes();
        [key.as_bytes(), &size, value].concat()
    };
    let list = [b"INFO".to_vec(), info("INAM", TITLE), info("IART", ARTIST)].concat();
    let wav = [fixture("gap_a.wav"), info("LIST", &list)].concat();
    let size = (wav.len() as u32 - 8).to_le_bytes();
    let wav = [&wav[..4], &size, &wav[8..]].concat();
    assert_eq!(names(read_as("wav", &wav)), both, "WAV");

    // Western text that is not UTF-8 is Latin-1.
    let read = read_as("flac", &flac(&[b"ARTIST=Bj\xF6rk"]));
    assert_eq!(read.artist, "Björk");
}

/// An ID3v1 tag has thirty bytes for a name, and cuts a longer one there: between the
/// two bytes of a Korean letter as well.
#[cfg(any(target_os = "macos", windows))]
#[test]
fn a_korean_name_cut_within_a_letter_is_read_up_to_it() {
    let field = |text: &[u8]| {
        let mut field = [0; 30];
        let len = text.len().min(30);
        field[..len].copy_from_slice(&text[..len]);
        field
    };
    let old = |title: &[u8]| {
        let names = [field(title), field(ARTIST), field(b"Album")].concat();
        let tag = [b"TAG", &names[..], b"1999", &field(b""), &[255]].concat();
        assert_eq!(tag.len(), 128);
        let read = mp3(&[], &tag);
        assert_eq!(
            (read.artist.as_str(), read.album.as_str()),
            ("가수", "Album")
        );
        read.title
    };
    let long = TITLE.repeat(8);
    assert_eq!(old(&long), "제목".repeat(7) + "제");
    assert_eq!(
        old(&[b"a", &long[..]].concat()),
        "a".to_string() + &"제목".repeat(7)
    );
    // A name in Latin letters that ends with an accented one is left as it is.
    let western = b"Une chanson qui parle du caf\xE9s";
    assert_eq!(western.len(), 30);
    assert_eq!(old(western), "Une chanson qui parle du cafés");
    let western = b"Une chanson qui parle d'un caf\xE9";
    assert_eq!(old(western), "Une chanson qui parle d'un caf");
    let western = b"Une chanson qui parle des caf\xE9";
    assert_eq!(western.len(), 30);
    assert_eq!(old(western), "Une chanson qui parle des café");
}

/// Damage at random places of a tag, sizes and flags included, ends in a tag or in an
/// error. (`read_tags` would hold a panic of the reader back; it is asked directly.)
#[test]
fn a_damaged_tag_is_read_or_refused() {
    use lofty::file::AudioFile;
    let mut noise = crate::testing::Noise::new(20_261_225);
    let fixture = fixture("gap_a.mp3");
    let picture = [&b"\0image/png\0\x03\0"[..], &[0x55; 300]].concat();
    let extended = b"\0\0\0\x0A\x80\0\0\0\0\0\x12\x34\x56\x78";
    let mut read = 0;
    for round in 0..4_000 {
        let version = 3 + (round % 2) as u8;
        let frame = if round % 4 < 2 { frame3 } else { frame4 };
        let frames = [
            frame("TIT2", &utf16(b"\xFF\xFE", "제목")),
            frame("TDRC", &utf8("2017-04-21")),
            frame("APIC", &picture),
            frame("COMM", b"\x01eng\xFF\xFE\0\0\xFF\xFEa\0"),
            frame("TRCK", &latin1("3/12")),
            frame("TPE1", &utf8("가수")),
        ];
        let flags = [0, 0x40, 0x80, 0xC0][noise.below(4)];
        let head = if flags & 0x40 != 0 {
            &extended[..]
        } else {
            &[]
        };
        let mut tag = id3v2(version, flags, head, &frames);
        for _ in 0..noise.below(6) {
            // (Not the first four bytes: they make it a tag of this kind.)
            let at = 4 + noise.below(tag.len() - 4);
            tag[at] = noise.bytes(1)[0];
        }
        let file = [&tag, &fixture[44..4_000]].concat();
        let options = lofty::config::ParseOptions::new();
        let file = lofty::mpeg::MpegFile::read_from(&mut std::io::Cursor::new(file), options);
        read += usize::from(file.is_ok_and(|file| file.contains_tag()));
    }
    assert!(read > 2_000, "{read} tags could be read");
}
