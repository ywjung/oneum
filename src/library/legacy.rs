//! Korean text from before Unicode.
//!
//! Music files and lyric files that were tagged on Korean Windows years ago hold their
//! text in the system code page of the time (CP949, a superset of EUC-KR) without
//! saying so: an ID3 tag declares "Latin-1", a `.lrc` or `.m3u` file declares nothing.
//! Read as declared, "가사" comes out as "°¡»ç". This module recognises such text and
//! reads it as what it is.
//!
//! Recognising is strict, so that Western text with accents is left alone: every byte
//! above ASCII must be part of a well-formed two-byte character, and at least one of
//! those must be a Hangul syllable of the basic set that no Western word would hold.
//! Such a syllable takes two accented letters or signs in a row, which most Western
//! words do not have ("°¡", "¾Æ"); the words that do ("CORAÇÃO", "Ääni") are told by
//! their shape (see [`western_word`]). The conversion itself is the operating system's.

/// True if `bytes` are well-formed CP949 with at least one common Hangul syllable
/// that is not part of what reads as a Western word.
pub(crate) fn is_korean_cp949(bytes: &[u8]) -> bool {
    let mut hangul = false;
    // Where the word that was judged last ends, and whether it reads as a Western
    // one: a word is judged once, however many syllables it holds.
    let mut judged = (0, false);
    let mut at = 0;
    while let Some(first) = bytes.get(at) {
        if first.is_ascii() {
            at += 1;
            continue;
        }
        let Some(second) = bytes.get(at + 1) else {
            return false; // a lead byte with nothing after it
        };
        let well_formed = match first {
            // The extension area: syllables added by CP949, trail bytes include letters.
            0x81..=0xC6 => matches!(second, 0x41..=0x5A | 0x61..=0x7A | 0x81..=0xFE),
            // KS X 1001 proper only.
            0xC7..=0xFE => matches!(second, 0xA1..=0xFE),
            _ => false,
        };
        if !well_formed {
            return false;
        }
        // The 2,350 syllables of KS X 1001: rows 0xB0 to 0xC8.
        if !hangul && matches!(first, 0xB0..=0xC8) && *second >= 0xA1 {
            if at >= judged.0 {
                judged = western_word(bytes, at);
            }
            hangul = !judged.1;
        }
        at += 2;
    }
    hangul
}

/// Where the word around the byte at `at` ends, and whether it reads as a Western
/// word when every byte is taken for the Latin-1 character of its value.
///
/// Two accented letters in a row are the bytes of a Hangul syllable: "ÇÃ" is "플",
/// "Ää" is "콴". A Western word with such a pair is told from Korean by the rest of
/// it: it has plain letters too ("CORAÇÃO", "Ääni"), it is made of letters only, and
/// it is written as words are, all in capitals or in small letters after the first.
/// The marks that Western writing sets against a word may stand at its ends ("¿Él",
/// "«VOILÀ»", "1ºÁlbum"), and "´" inside it where an apostrophe was meant
/// ("L´École"). Korean read as Latin-1 hardly ever looks like that: a syllable is
/// mostly a sign and a letter ("°¡", "¸ù"), stands apart from Latin letters, or mixes
/// capitals and small letters as no word does ("DJÄí" for "DJ쿠").
///
/// What does look like it ("IUÀÇ" for "IU의", when nothing else in the text is
/// Korean) stays as it is: text that may be Western is not made Korean.
fn western_word(bytes: &[u8], at: usize) -> (usize, bool) {
    /// ¡ ª « º » ¿
    const MARKS: [u8; 6] = [0xA1, 0xAA, 0xAB, 0xBA, 0xBB, 0xBF];
    /// ´
    const ACUTE: u8 = 0xB4;
    // Letters, and everything that can be half of a syllable.
    let of_a_word = |b: &u8| b.is_ascii_alphabetic() || *b >= 0xA1;
    // (× and ÷ lie among the letters.)
    let capital = |b: &u8| b.is_ascii_uppercase() || (matches!(b, 0xC0..=0xDE) && *b != 0xD7);
    let small = |b: &u8| b.is_ascii_lowercase() || (matches!(b, 0xDF..=0xFF) && *b != 0xF7);

    let start = bytes[..at]
        .iter()
        .rposition(|b| !of_a_word(b))
        .map_or(0, |before| before + 1);
    let end = bytes[at..]
        .iter()
        .position(|b| !of_a_word(b))
        .map_or(bytes.len(), |after| at + after);
    let mut word = &bytes[start..end];
    while let [first, rest @ ..] = word
        && MARKS.contains(first)
    {
        word = rest;
    }
    while let [rest @ .., last] = word
        && MARKS.contains(last)
    {
        word = rest;
    }
    let western = word.iter().any(u8::is_ascii_alphabetic)
        && word.split(|b| *b == ACUTE).all(|part| {
            part.iter().all(capital)
                || (part.first().is_none_or(|b| capital(b) || small(b))
                    && part.iter().skip(1).all(small))
        });
    (end, western)
}

/// `bytes` read as CP949, if that is what they are.
pub(crate) fn from_cp949(bytes: &[u8]) -> Option<String> {
    if !is_korean_cp949(bytes) {
        return None;
    }
    let text = crate::platform::decode_cp949(bytes)?;
    let sound = !text.contains('\u{fffd}') && text.chars().any(|c| ('가'..='힣').contains(&c));
    sound.then_some(text)
}

/// The Korean text behind a string that was read as Latin-1 ("°¡»ç" → "가사"). `None`
/// for anything else, which is nearly everything: ASCII, real Unicode, Western text.
pub(crate) fn repair(text: &str) -> Option<String> {
    if text.is_ascii() {
        return None;
    }
    // Latin-1 is the first 256 code points: each character is the byte it came from.
    let bytes: Vec<u8> = text
        .chars()
        .map(|c| u8::try_from(u32::from(c)).ok())
        .collect::<Option<_>>()?;
    from_cp949(&bytes)
}

/// Text in the Western code page of Windows (Windows-1252, a superset of Latin-1), as
/// an old CUE sheet ripped there or a plain `.m3u` holds it. Every byte is a character:
/// the few that code page leaves open stand for the control character of their value.
pub(crate) fn from_windows_1252(bytes: &[u8]) -> String {
    const HIGH: [char; 32] = [
        '\u{20AC}', '\u{81}', '\u{201A}', '\u{192}', '\u{201E}', '\u{2026}', '\u{2020}',
        '\u{2021}', '\u{2C6}', '\u{2030}', '\u{160}', '\u{2039}', '\u{152}', '\u{8D}', '\u{17D}',
        '\u{8F}', '\u{90}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}',
        '\u{2014}', '\u{2DC}', '\u{2122}', '\u{161}', '\u{203A}', '\u{153}', '\u{9D}', '\u{17E}',
        '\u{178}',
    ];
    bytes
        .iter()
        .map(|&b| match b {
            0x80..=0x9F => HIGH[usize::from(b - 0x80)],
            _ => char::from(b),
        })
        .collect()
}

/// The text of a file that does not say how it is encoded: UTF-8 (with or without a
/// byte order mark), UTF-16 with one, or Korean in CP949. `None` if it is none of
/// these: it is then not shown rather than shown as garbage.
pub(crate) fn decode_file(bytes: &[u8]) -> Option<String> {
    let utf16 = |bytes: &[u8], big_endian: bool| {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                if big_endian {
                    u16::from_be_bytes(*pair)
                } else {
                    u16::from_le_bytes(*pair)
                }
            })
            .collect();
        String::from_utf16(&units).ok()
    };
    match bytes {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, false),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, true),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8(rest.to_vec()).ok(),
        _ => String::from_utf8(bytes.to_vec())
            .ok()
            .or_else(|| from_cp949(bytes)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "가사" and "아이유" as CP949 bytes.
    const GASA: [u8; 4] = [0xB0, 0xA1, 0xBB, 0xE7];
    const IU: [u8; 6] = [0xBE, 0xC6, 0xC0, 0xCC, 0xC0, 0xAF];

    fn as_latin1(bytes: &[u8]) -> String {
        bytes.iter().map(|b| char::from(*b)).collect()
    }

    /// A sheet in the Western code page reads as written, and is not taken for
    /// Korean: "Björk – Jóga" stays as it is.
    #[test]
    fn western_text_of_old_windows_is_read_as_written() {
        let bytes = b"Bj\xF6rk \x96 J\xF3ga \x80 \x93Hyper\x94";
        assert_eq!(decode_file(bytes), None, "neither Unicode nor Korean");
        assert_eq!(from_windows_1252(bytes), "Björk – Jóga € “Hyper”");
        assert_eq!(from_windows_1252(b"plain"), "plain");
    }

    #[test]
    fn korean_in_the_old_code_page_is_recognised() {
        assert!(is_korean_cp949(&GASA));
        assert!(is_korean_cp949(&IU));
        // With ASCII around it, as in a file name or a title with a number.
        let mut mixed = b"01. ".to_vec();
        mixed.extend(IU);
        mixed.extend(b" - Track (Live).mp3");
        assert!(is_korean_cp949(&mixed));
        // A syllable from the extension area next to common ones.
        assert!(is_korean_cp949(&[0x8C, 0x63, 0xB0, 0xA1]));
        // Not it: plain ASCII, a lead byte at the end, a lead byte before a digit,
        // bytes that are not lead bytes.
        assert!(!is_korean_cp949(b"Plain title"));
        assert!(!is_korean_cp949(&[0xB0, 0xA1, 0xBB]));
        assert!(!is_korean_cp949(&[0xB0, 0x31]));
        assert!(!is_korean_cp949(&[0x80, 0xA1]));
        assert!(!is_korean_cp949(&[0xFF, 0xA1]));
        assert!(!is_korean_cp949(&[]));
    }

    #[test]
    fn western_text_with_accents_is_left_alone() {
        for title in [
            "Beyoncé",
            "Motörhead",
            "Sigur Rós",
            "Mötley Crüe",
            "Déjà Vu",
            "DÉJÀ VU",
            "Ändern",
            "Señor Coconut",
            "naïve",
            "¿Qué pasa?",
            "Ærø",
            "Âme",
            "Für Elise",
            "Café del Mar, Vol. 3",
            "Garçon",
            "Ó Paí, Ó",
            "Les Misérables: À la volonté du peuple",
        ] {
            assert_eq!(repair(title), None, "{title}");
        }
        // Real Unicode and plain ASCII are never touched.
        assert_eq!(repair("아이유 — 밤편지"), None);
        assert_eq!(repair("Plain title"), None);
        assert_eq!(repair(""), None);
    }

    /// Two accented letters in a row are the bytes of a Hangul syllable ("ÇÃ" is
    /// "플", "Ää" is "콴"). A Western word that holds such a pair stays the word it is:
    /// in capitals, with a capital first, with the marks Western writing sets against
    /// a word, and with "´" typed for an apostrophe.
    #[test]
    fn western_words_with_two_accents_in_a_row_are_left_alone() {
        for title in [
            "CORAÇÃO",
            "CANÇÕES DE AMOR",
            "AÇÃO",
            "EDIÇÃO LIMITADA",
            "AÇÚCAR",
            "MAÇÃ",
            "Ääni",
            "Äänet",
            "ÄÄNI",
            "PÄÄ",
            "SÄÄ",
            "BÄÄ BÄÄ",
            "JÄÄÄÄR",
            "ÁÐUR",
            "Æði",
            "¿Él o yo?",
            "¿África?",
            "«VOILÀ»",
            "«ALLÁ»",
            "L´ÂME",
            "L´École",
            "D´Ávila",
            "1ºÁlbum",
        ] {
            let bytes: Vec<u8> = title.chars().map(|c| c as u8).collect();
            assert!(!is_korean_cp949(&bytes), "{title}");
            assert_eq!(repair(title), None, "{title}");
            assert_eq!(from_cp949(&bytes), None, "{title}");
        }
        // A whole sheet or list in capitals is no more Korean than one word of it.
        let sheet =
            b"PERFORMER \"JO\xC3O\"\r\nTITLE \"CORA\xC7\xC3O\"\r\nTITLE \"CAN\xC7\xD5ES\"\r\n";
        assert_eq!(decode_file(sheet), None);
    }

    /// What Korean users have: short names, and names next to Latin letters. A
    /// syllable read as Latin-1 is mostly a sign and a letter ("¸ù"), stands apart
    /// from the Latin letters, or mixes capitals and small letters as no word does.
    #[test]
    fn short_korean_names_next_to_latin_letters_are_recognised() {
        for (name, bytes) in [
            ("꽃", &b"\xB2\xC9"[..]),
            ("한", b"\xC7\xD1"),
            ("눈", b"\xB4\xAB"),
            ("해", b"\xC7\xD8"),
            ("플", b"\xC7\xC3"),
            ("이하이", b"\xC0\xCC\xC7\xCF\xC0\xCC"),
            ("MC몽", b"MC\xB8\xF9"),
            ("김C", b"\xB1\xE8C"),
            ("비 (Rain)", b"\xBA\xF1 (Rain)"),
            ("DJ 쿠", b"DJ \xC4\xED"),
            ("DJ쿠", b"DJ\xC4\xED"),
            ("A형", b"A\xC7\xFC"),
            ("MC한새", b"MC\xC7\xD1\xBB\xF5"),
            ("god의 길", b"god\xC0\xC7 \xB1\xE6"),
            ("IU의 밤", b"IU\xC0\xC7 \xB9\xE3"),
            ("꽃.mp3", b"\xB2\xC9.mp3"),
        ] {
            assert!(is_korean_cp949(bytes), "{name}");
            #[cfg(any(target_os = "macos", windows))]
            {
                assert_eq!(from_cp949(bytes).as_deref(), Some(name));
                assert_eq!(repair(&as_latin1(bytes)).as_deref(), Some(name));
            }
        }
    }

    /// Given up, so that no Western word is made Korean: syllables that read as
    /// accented capitals and stand right against Latin capitals ("IUÀÇ" for "IU의"),
    /// or after a "´" that may be an apostrophe, with nothing else Korean in the text.
    #[test]
    fn what_may_be_a_western_word_is_not_made_korean() {
        for (name, bytes) in [
            ("IU의", &b"IU\xC0\xC7"[..]),
            ("K팝", b"K\xC6\xCB"),
            ("Love는", b"Love\xB4\xC2"),
        ] {
            assert!(!is_korean_cp949(bytes), "{name}");
        }
    }

    /// Each word is looked at once, however many syllables it holds: a megabyte
    /// without a space is told in the time it takes to read it.
    #[test]
    fn a_long_word_is_judged_once() {
        let mut western = b"A".to_vec();
        western.extend(b"\xC7\xC3".repeat(500_000));
        let mut korean = b"\xB0\xA1".to_vec();
        korean.extend(b"\xC7\xC3".repeat(500_000));
        let started = std::time::Instant::now();
        assert!(!is_korean_cp949(&western));
        assert!(is_korean_cp949(&korean));
        // Western words by the hundred thousand, each with its pair.
        let many = b"CORA\xC7\xC3O ".repeat(100_000);
        assert!(!is_korean_cp949(&many));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn mojibake_from_a_latin1_tag_is_read_as_korean() {
        assert_eq!(repair(&as_latin1(&GASA)).as_deref(), Some("가사"));
        assert_eq!(repair("°¡»ç").as_deref(), Some("가사"));
        assert_eq!(repair(&as_latin1(&IU)).as_deref(), Some("아이유"));
        let mut mixed = b"01. ".to_vec();
        mixed.extend(IU);
        mixed.extend(b" (Live)");
        assert_eq!(
            repair(&as_latin1(&mixed)).as_deref(),
            Some("01. 아이유 (Live)")
        );
        // Repaired text needs no further repair.
        assert_eq!(repair("가사"), None);
    }

    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn files_are_read_in_the_encoding_they_are_in() {
        assert_eq!(
            decode_file("유니코드".as_bytes()).as_deref(),
            Some("유니코드")
        );
        assert_eq!(
            decode_file(b"\xEF\xBB\xBFwith a mark").as_deref(),
            Some("with a mark")
        );
        let utf16: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain("가사".encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert_eq!(decode_file(&utf16).as_deref(), Some("가사"));
        let utf16_be: Vec<u8> = [0xFE, 0xFF]
            .into_iter()
            .chain("가사".encode_utf16().flat_map(u16::to_be_bytes))
            .collect();
        assert_eq!(decode_file(&utf16_be).as_deref(), Some("가사"));
        let mut old: Vec<u8> = b"[00:01.00]".to_vec();
        old.extend(GASA);
        assert_eq!(decode_file(&old).as_deref(), Some("[00:01.00]가사"));
        // Neither Unicode nor Korean: not guessed at.
        assert_eq!(decode_file(&[0xE9, 0x20, 0xE8]), None);
        assert_eq!(decode_file(b"").as_deref(), Some(""));
    }
}
