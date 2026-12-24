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
//! their shape and by the pair itself (see [`western_word`]). Where the two readings
//! cannot be told apart the text is taken for Korean: those are the files of the
//! people this player is made for. The conversion itself is the operating system's.

/// ¡ ª « º » ¿: the marks Western writing sets against a word.
const MARKS: [u8; 6] = [0xA1, 0xAA, 0xAB, 0xBA, 0xBB, 0xBF];
/// « »: either may open a quotation, and the other close it.
const GUILLEMETS: [u8; 2] = [0xAB, 0xBB];
/// ´, typed where an apostrophe was meant.
const ACUTE: u8 = 0xB4;
/// º, after a number.
const ORDINAL: u8 = 0xBA;
/// ¿ and ¡, which open a Spanish question and exclamation.
const QUESTION: u8 = 0xBF;
const EXCLAMATION: u8 = 0xA1;
/// Á É Í Ó Ú: the accented letters a Spanish word begins with.
const SPANISH_VOWELS: [u8; 5] = [0xC1, 0xC9, 0xCD, 0xD3, 0xDA];
/// À È à è: the words that stand alone after an elision ("jusqu´à", "c´è").
const ELIDED: [u8; 4] = [0xC0, 0xC8, 0xE0, 0xE8];
/// The pairs of accented capitals that words in capitals begin with: "ÄÄNI",
/// "ÁÐUR", "ÁÆTLUN", "ÁÞEKKUR", "ÆÐI", "ÇÖL", "ÇÜNKÜ", "ÇËSHTJE".
const STARTS: [[u8; 2]; 8] = [
    [0xC4, 0xC4],
    [0xC1, 0xD0],
    [0xC1, 0xC6],
    [0xC1, 0xDE],
    [0xC6, 0xD0],
    [0xC7, 0xD6],
    [0xC7, 0xDC],
    [0xC7, 0xCB],
];
/// The pairs of accented capitals that words in capitals end in: "MAÇÃ",
/// "ABRAÇÁ-LA", "CANÇÓ", "AVANÇÀ", "PÄÄ", "RÁÐ", "HÆÐ".
const ENDS: [[u8; 2]; 7] = [
    [0xC7, 0xC3],
    [0xC7, 0xC1],
    [0xC7, 0xD3],
    [0xC7, 0xC0],
    [0xC4, 0xC4],
    [0xC1, 0xD0],
    [0xC6, 0xD0],
];

/// Letters, and everything that can be half of a syllable.
fn of_a_word(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte >= 0xA1
}

/// A capital letter of Latin-1 (× lies among them).
fn capital(byte: u8) -> bool {
    byte.is_ascii_uppercase() || (matches!(byte, 0xC0..=0xDE) && byte != 0xD7)
}

/// A small letter of Latin-1 (÷ lies among them).
fn small(byte: u8) -> bool {
    byte.is_ascii_lowercase() || (matches!(byte, 0xDF..=0xFF) && byte != 0xF7)
}

/// One of the 2,350 syllables of KS X 1001: rows 0xB0 to 0xC8.
fn common_syllable(lead: u8, trail: u8) -> bool {
    matches!(lead, 0xB0..=0xC8) && trail >= 0xA1
}

/// True if `bytes` are well-formed CP949 with at least one common Hangul syllable
/// that is not part of what reads as a Western word.
pub(crate) fn is_korean_cp949(bytes: &[u8]) -> bool {
    let mut hangul = false;
    // Where the word that was judged last ends, and whether it reads as a Western
    // one: a word is judged once, however many syllables it holds.
    let mut judged = (0, false);
    // Whether a quotation mark has stood at the start of a word so far.
    let mut quoting = false;
    let mut at = 0;
    while let Some(&first) = bytes.get(at) {
        if first.is_ascii() {
            at += 1;
            continue;
        }
        let Some(&second) = bytes.get(at + 1) else {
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
        quoting |= GUILLEMETS.contains(&first)
            && at
                .checked_sub(1)
                .and_then(|before| bytes.get(before))
                .is_none_or(|before| !of_a_word(*before));
        if !hangul && common_syllable(first, second) {
            if at >= judged.0 {
                judged = western_word(bytes, at, quoting);
            }
            hangul = !judged.1;
        }
        at += 2;
    }
    hangul
}

/// Where the word around the byte at `at` ends, and whether it reads as a Western
/// word when every byte is taken for the Latin-1 character of its value. `at` is
/// where the first common syllable of the word begins; `quoting` says that a
/// quotation was opened by then.
///
/// Two accented letters in a row are the bytes of a Hangul syllable: "ÇÃ" is "플",
/// "Ää" is "콴". A Western word with such a pair is told from Korean in two ways.
///
/// By its shape: it has plain letters too ("CORAÇÃO", "Ääni"), it is made of letters
/// only, and it is written as words are, all in capitals or in small letters after
/// the first. The marks that Western writing sets against a word may stand at its
/// ends ("¿Él", "«VOILÀ»", "1ºÁlbum"), and "´" inside it where an apostrophe was
/// meant ("L´École"). Much Korean read as Latin-1 does not look like that: a syllable
/// is mostly a sign and a letter ("°¡", "¸ù"), or mixes capitals and small letters as
/// no word does ("DJÄí" for "DJ쿠").
///
/// By the pair: the shape alone would keep "X파일" ("XÆÄÀÏ"), "IU의" ("IUÀÇ"),
/// "Love는" ("Love´Â") and "TV에" ("TV¿¡") from being read, and names like these are
/// what Korean files are full of. So every pair that could be a syllable must stand
/// where Western writing has such a pair (see [`western_pair`]): mostly between the
/// plain letters of a word, while a syllable joined to a Latin name comes after it.
///
/// What is given up, when nothing else in the text is Korean: syllables with plain
/// letters on both sides in one word ("X파일OST"), and the few syllables that are a
/// pair Western words begin or end with ("CD플", "PC컴").
fn western_word(bytes: &[u8], at: usize, quoting: bool) -> (usize, bool) {
    let start = bytes[..at]
        .iter()
        .rposition(|b| !of_a_word(*b))
        .map_or(0, |before| before + 1);
    let end = bytes[at..]
        .iter()
        .position(|b| !of_a_word(*b))
        .map_or(bytes.len(), |after| at + after);
    let word = &bytes[start..end];
    // The plain letters of the word: without one it is not a Western word.
    let (Some(first_plain), Some(last_plain)) = (
        word.iter().position(u8::is_ascii_alphabetic),
        word.iter().rposition(u8::is_ascii_alphabetic),
    ) else {
        return (end, false);
    };
    let (first_plain, last_plain) = (start + first_plain, start + last_plain);
    // The word without the marks at its ends (a plain letter is no mark, so there
    // is something between them).
    let from = start + word.iter().position(|b| !MARKS.contains(b)).unwrap_or(0);
    let to = start
        + word
            .iter()
            .rposition(|b| !MARKS.contains(b))
            .map_or(word.len(), |last| last + 1);
    let shaped = bytes[from..to].split(|b| *b == ACUTE).all(|part| {
        part.iter().all(|b| capital(*b))
            || (part.first().is_none_or(|b| capital(*b) || small(*b))
                && part.iter().skip(1).all(|b| small(*b)))
    });
    if !shaped {
        return (end, false);
    }
    let after_a_digit = start
        .checked_sub(1)
        .and_then(|before| bytes.get(before))
        .is_some_and(u8::is_ascii_digit);
    // The syllables of the word, stepped through as the reader above does. Those
    // before `at` are none of the common ones.
    let mut pair = at;
    while pair + 1 < end {
        let (lead, trail) = (bytes[pair], bytes[pair + 1]);
        if lead.is_ascii() {
            pair += 1;
            continue;
        }
        let place = Place {
            first: pair == start,
            after_plain: first_plain < pair,
            before_plain: pair + 1 < last_plain,
            last: pair + 2 >= to,
            after_a_digit,
            quoting,
        };
        if common_syllable(lead, trail) && !western_pair(lead, trail, place) {
            return (end, false);
        }
        pair += 2;
    }
    (end, true)
}

/// Where in its word a pair of bytes stands.
#[derive(Clone, Copy)]
struct Place {
    /// Nothing of the word comes before it.
    first: bool,
    /// A plain letter of the word comes before it.
    after_plain: bool,
    /// A plain letter of the word comes after it.
    before_plain: bool,
    /// Nothing but marks comes after it in the word.
    last: bool,
    /// A digit stands right before the word.
    after_a_digit: bool,
    /// A quotation mark has stood at the start of a word, this one or an earlier.
    quoting: bool,
}

/// True if Western writing has the two characters `lead` and `trail` next to each
/// other at `place`, in a word that has the shape of one. Everything else is taken
/// for the Hangul syllable the two bytes also are.
fn western_pair(lead: u8, trail: u8, place: Place) -> bool {
    match lead {
        // An elision, "L´École", "D´Ávila": the word goes on after the accented
        // letter, or it is the "à" or "è" that stands alone ("jusqu´à", "c´è").
        // "Love´Â" is "Love는".
        ACUTE => {
            place.after_plain && (place.before_plain || (place.last && ELIDED.contains(&trail)))
        }
        // "¿Él", "¿África", "¿¡QUE": a Spanish word begins.
        QUESTION => {
            // The capital of a small accented letter is 0x20 below it.
            let as_capital = if matches!(trail, 0xE0..=0xFE) {
                trail - 0x20
            } else {
                trail
            };
            place.before_plain && (trail == EXCLAMATION || SPANISH_VOWELS.contains(&as_capital))
        }
        // "1ºÁlbum": the word is written right after the sign of the number.
        ORDINAL => place.before_plain && place.first && place.after_a_digit,
        // "»Ärger": a quotation opens.
        0xBB => place.before_plain,
        // An accented capital, À to È, and
        0xC0..=0xC8 => {
            if GUILLEMETS.contains(&trail) {
                // the mark that closes a quotation, "«ALLÁ»". Where none was
                // opened, "FMÀ»" is "FM을".
                place.quoting && place.last
            } else if capital(trail) {
                // a second one: between the plain letters of the word ("CORAÇÃO",
                // "JÄÄÄÄR"), or one of the few pairs such words begin or end with.
                // "IUÀÇ" is "IU의", "ÀÌPD" is "이PD".
                (place.before_plain && (place.after_plain || STARTS.contains(&[lead, trail])))
                    || (place.last && ENDS.contains(&[lead, trail]))
            } else {
                // a small letter, as a word begins: "Ääni", "Æði", "Çöl".
                small(trail) && place.before_plain
            }
        }
        // The other signs (° ± ² ³ µ ¶ · ¸ ¹ ¼ ½ ¾) are no part of a word.
        _ => false,
    }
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

    /// The bytes of text in the Western code page, one for each character.
    fn latin1(text: &str) -> Vec<u8> {
        text.chars()
            .map(|c| u8::try_from(u32::from(c)).expect("a character of Latin-1"))
            .collect()
    }

    /// The syllables the names below are written with, and their two bytes in CP949.
    const SYLLABLES: [(char, [u8; 2]); 45] = [
        ('가', [0xB0, 0xA1]),
        ('길', [0xB1, 0xE6]),
        ('김', [0xB1, 0xE8]),
        ('꽃', [0xB2, 0xC9]),
        ('눈', [0xB4, 0xAB]),
        ('는', [0xB4, 0xC2]),
        ('님', [0xB4, 0xD4]),
        ('다', [0xB4, 0xD9]),
        ('랑', [0xB6, 0xFB]),
        ('몽', [0xB8, 0xF9]),
        ('밤', [0xB9, 0xE3]),
        ('비', [0xBA, 0xF1]),
        ('사', [0xBB, 0xE7]),
        ('새', [0xBB, 0xF5]),
        ('스', [0xBD, 0xBA]),
        ('아', [0xBE, 0xC6]),
        ('에', [0xBF, 0xA1]),
        ('오', [0xBF, 0xC0]),
        ('와', [0xBF, 0xCD]),
        ('유', [0xC0, 0xAF]),
        ('은', [0xC0, 0xBA]),
        ('을', [0xC0, 0xBB]),
        ('의', [0xC0, 0xC7]),
        ('이', [0xC0, 0xCC]),
        ('일', [0xC0, 0xCF]),
        ('조', [0xC1, 0xB6]),
        ('지', [0xC1, 0xF6]),
        ('집', [0xC1, 0xFD]),
        ('최', [0xC3, 0xD6]),
        ('카', [0xC4, 0xAB]),
        ('컴', [0xC4, 0xC4]),
        ('쿠', [0xC4, 0xED]),
        ('타', [0xC5, 0xB8]),
        ('턴', [0xC5, 0xCF]),
        ('팀', [0xC6, 0xC0]),
        ('파', [0xC6, 0xC4]),
        ('판', [0xC6, 0xC7]),
        ('팝', [0xC6, 0xCB]),
        ('패', [0xC6, 0xD0]),
        ('편', [0xC6, 0xED]),
        ('플', [0xC7, 0xC3]),
        ('하', [0xC7, 0xCF]),
        ('한', [0xC7, 0xD1]),
        ('해', [0xC7, 0xD8]),
        ('형', [0xC7, 0xFC]),
    ];

    /// `text` as a file from old Korean Windows holds it.
    fn cp949(text: &str) -> Vec<u8> {
        let mut bytes = Vec::new();
        for c in text.chars() {
            if c.is_ascii() {
                bytes.push(c as u8);
            } else {
                let (_, pair) = SYLLABLES
                    .iter()
                    .find(|(syllable, _)| *syllable == c)
                    .unwrap_or_else(|| panic!("{c} is not in the table"));
                bytes.extend(pair);
            }
        }
        bytes
    }

    /// The table above says what the system's own conversion says.
    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn the_syllables_of_the_tests_are_the_systems() {
        for (syllable, pair) in SYLLABLES {
            assert_eq!(
                crate::platform::decode_cp949(&pair),
                Some(syllable.to_string())
            );
        }
    }

    /// `name`, written in CP949, is read as Korean: from a file, and from a tag that
    /// declared it as Latin-1.
    fn assert_read_as_korean(name: &str) {
        let bytes = cp949(name);
        assert!(is_korean_cp949(&bytes), "{name}");
        #[cfg(any(target_os = "macos", windows))]
        {
            assert_eq!(from_cp949(&bytes).as_deref(), Some(name));
            assert_eq!(repair(&as_latin1(&bytes)).as_deref(), Some(name));
        }
    }

    /// `title`, written in the Western code page, stays as it is.
    fn assert_left_alone(title: &str) {
        let bytes = latin1(title);
        assert!(!is_korean_cp949(&bytes), "{title}");
        assert_eq!(repair(title), None, "{title}");
        assert_eq!(from_cp949(&bytes), None, "{title}");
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
            // Between the plain letters of a word in capitals.
            "CORAÇÃO",
            "CANÇÕES DE AMOR",
            "AÇÃO",
            "EDIÇÃO LIMITADA",
            "AÇÚCAR",
            "JÄÄÄÄR",
            "RÅÄMNE",
            "SMÅØER",
            "KVÆÐI",
            // At the end of one.
            "MAÇÃ",
            "CANÇÓ",
            "AVANÇÀ",
            "ABRAÇÁ-LA",
            "PÄÄ",
            "SÄÄ",
            "BÄÄ BÄÄ",
            "ELÄMÄÄ",
            "RÁÐ",
            "HÆÐ",
            // At the start of one.
            "ÄÄNI",
            "ÁÐUR",
            "ÁÆTLUN",
            "ÁÞEKKUR",
            "ÆÐI",
            "ÇÖL",
            "ÇÜNKÜ",
            "ÇËSHTJE",
            "Ääni",
            "Äänet",
            "Æði",
            "Çöl",
            // After a mark that opens, before one that closes.
            "¿Él o yo?",
            "¿África?",
            "¿ÁFRICA?",
            "«VOILÀ»",
            "«ALLÁ»",
            "«HOLA, ALLÁ»",
            "»VOILÀ«",
            "1ºÁlbum",
            // After "´" for an apostrophe.
            "L´ÂME",
            "L´École",
            "D´Ávila",
            "jusqu´à",
            "jusqu´à la mort",
            "JUSQU´À",
            "c´è",
            // No pair at all: one accent, or accents that are no syllable.
            "Motörhead",
            "Beyoncé",
            "Déjà Vu",
            "CRÉÉE",
        ] {
            assert_left_alone(title);
        }
        // With the dash of the Western code page of Windows, which Latin-1 lacks.
        assert!(!is_korean_cp949(b"Bj\xF6rk \x96 J\xF3ga"));
        assert_eq!(from_cp949(b"Bj\xF6rk \x96 J\xF3ga"), None);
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

    /// What Korean files are full of: a syllable or two joined to a Latin name. Read
    /// as Latin-1 many of these are accented capitals after capitals ("IUÀÇ"), a "´"
    /// and a letter ("Love´Â") or two marks ("TV¿¡"), which is the shape of a Western
    /// word; they are told by the pair, which no Western word has in that place.
    #[test]
    fn korean_joined_to_a_latin_name_is_recognised() {
        for name in [
            // Capitals, then syllables that read as accented capitals.
            "X파일",
            "U턴",
            "LP판",
            "Opening (TV판)",
            "A팀",
            "OK해",
            "DJ하하",
            "HOT한",
            "SAD한 LOVE",
            "LOVE해",
            "IU의",
            "IU의 Palette",
            "BTS의 Spring Day",
            "NELL의 Stay",
            "SES의 Dreams Come True",
            "K팝",
            // A word, then a syllable that begins with "´".
            "Love는",
            "TV는",
            "DJ님",
            "Good다",
            // A word, then a syllable of marks, or of a capital and a mark.
            "Seoul에",
            "TV에",
            "KBS에",
            "CL은",
            "FM을",
            "RC카",
            // A syllable that reads as capitals, then capitals.
            "이PD",
            "최PD",
            "오PD",
            "팀A",
            // Told by the shape alone, before and now.
            "Feel의",
            "MC몽",
            "김C",
            "조PD",
            "비 (Rain)",
            "DJ 쿠",
            "DJ쿠",
            "A형",
            "god의 길",
            "K팝스타",
            "2집",
            "MP3파일",
            "MC한새",
            "IU의 밤",
            // One and two syllables, and names of nothing else.
            "꽃",
            "한",
            "눈",
            "해",
            "플",
            "가사",
            "사랑",
            "아이유",
            "이하이",
            "밤편지",
            "꽃.mp3",
        ] {
            assert_read_as_korean(name);
        }
    }

    /// Given up, so that Western words keep their letters: a syllable with plain
    /// letters on both sides in one word, and the few syllables that are a pair
    /// Western words begin or end with ("ÇÃ" as in "MAÇÃ" is "플", "ÄÄ" as in "PÄÄ"
    /// and "ÄÄNI" is "컴", "ÆÐ" as in "HÆÐ" is "패", "¿Í" as in "¿Íntimo?" is "와"),
    /// when nothing else in the text is Korean.
    #[test]
    fn korean_that_stands_as_western_letters_do_is_given_up() {
        for name in ["CD플", "PC컴", "A패", "X파일OST", "컴A", "와U"] {
            assert!(!is_korean_cp949(&cp949(name)), "{name}");
        }
        // With anything else Korean next to it, it is read.
        for name in ["CD플 사랑", "가 X파일OST"] {
            assert_read_as_korean(name);
        }
    }

    /// Given up the other way, so that Korean names are read: accented letters where
    /// Western writing seldom has them. A word of accented letters only, the mark
    /// that closes a quotation that was never opened, two accented capitals at the
    /// end of a word that are not one of the known endings.
    #[test]
    fn accents_where_western_writing_has_none_are_read_as_korean() {
        for title in ["ÄÄ", "VOILÀ»", "GENÇÖ", "ÀÌPOD", "Love´Â", "´Âme"] {
            assert!(is_korean_cp949(&latin1(title)), "{title}");
        }
    }

    /// Each word is looked at once, however many syllables it holds: a megabyte
    /// without a space is told in the time it takes to read it.
    #[test]
    fn a_long_word_is_judged_once() {
        // "A", half a million times "ÇÃ", "O": a pair between plain letters.
        let mut western = b"A".to_vec();
        western.extend(b"\xC7\xC3".repeat(500_000));
        western.push(b'O');
        let mut korean = b"\xB0\xA1".to_vec();
        korean.extend(b"\xC7\xC3".repeat(500_000));
        let started = crate::testing::Work::begin();
        assert!(!is_korean_cp949(&western));
        assert!(is_korean_cp949(&korean));
        // Western words by the hundred thousand, each with its pair.
        let many = b"CORA\xC7\xC3O ".repeat(100_000);
        assert!(!is_korean_cp949(&many));
        assert!(started.done() < std::time::Duration::from_secs(2));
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
