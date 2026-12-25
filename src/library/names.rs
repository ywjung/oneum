//! Whose a song is: the separate names in its artist tags.
//!
//! A tag names several artists in one of three ways: as several values (kept apart
//! when the file is read, see `model::Credits`), in one value with ";" or " / "
//! between them, or as "A feat. B". A comma or "&" is never taken for a separator:
//! they are parts of names ("Earth, Wind & Fire", "Simon & Garfunkel"), and one artist
//! torn in two is worse than two left together.
use super::details;
use crate::model::Track;

/// What comes before a guest's name in an artist tag, in lower case. Each stands as a
/// word of its own: after a blank or a bracket, and before a blank.
const FEATURING: [&str; 5] = ["feat.", "feat", "ft.", "featuring", "ft"];

/// The one of them that is a word of names too ("Six Ft Hick"): it is taken for what
/// it means here only behind a bracket.
const ALSO_A_WORD: &str = "ft";

/// `text` parted at the word that brings in the guests: the artists before it and the
/// guests after it. `None` without such a word, or with nothing on one of its sides.
fn parted(text: &str) -> Option<(&str, &str)> {
    // (Positions are of the text itself: only ASCII letters are compared, whose lower
    // case is as long as they are.)
    let bytes = text.as_bytes();
    for (at, _) in text.char_indices().filter(|(at, _)| *at > 0) {
        let before = bytes[at - 1];
        if !(before == b' ' || before == b'(' || before == b'[') {
            continue;
        }
        let word = FEATURING.iter().find(|word| {
            (**word != ALSO_A_WORD || before != b' ')
                && bytes[at..]
                    .get(..word.len())
                    .is_some_and(|start| start.eq_ignore_ascii_case(word.as_bytes()))
                && bytes.get(at + word.len()) == Some(&b' ')
        });
        let Some(word) = word else { continue };
        let artists = text[..at].trim_end_matches([' ', '(', '[']).trim();
        let guests = text[at + word.len()..].trim();
        // The bracket that was opened before the word is closed after the guests.
        let guests = match before {
            b'(' => guests.strip_suffix(')').unwrap_or(guests),
            b'[' => guests.strip_suffix(']').unwrap_or(guests),
            _ => guests,
        };
        return (!artists.is_empty() && !guests.trim().is_empty())
            .then(|| (artists, guests.trim()));
    }
    None
}

/// The names in an artist tag: `text` as the library shows it, `values` the names it
/// held as several values (empty: it held one). First the artists, then the guests.
fn split(text: &str, values: &[String]) -> (Vec<String>, Vec<String>) {
    // Most tags: one name, which is taken as it is. (Not with blanks in a row, which
    // are one blank in a name that is told from others: "The  Band" is to be the same
    // artist alone and in "The  Band feat. Another".)
    if values.is_empty()
        && !text.contains([';', '\0'])
        && !text.contains("  ")
        && !text.contains(" / ")
        && parted(text).is_none()
    {
        return (
            (!text.is_empty())
                .then(|| text.to_string())
                .into_iter()
                .collect(),
            Vec::new(),
        );
    }
    let given: Vec<&str> = if values.is_empty() {
        vec![text]
    } else {
        values.iter().map(String::as_str).collect()
    };
    let mut artists: Vec<&str> = Vec::new();
    let mut guests: Vec<&str> = Vec::new();
    for value in given {
        match parted(value) {
            Some((before, after)) => {
                artists.push(before);
                guests.push(after);
            }
            None => artists.push(value),
        }
    }
    (details::names(artists), details::names(guests))
}

/// The artists the song is filed under in the artist view: those of the album artist
/// tag, or without one those of the artist tag. A song without either is filed under
/// the empty name.
pub fn filed_under(track: &Track) -> Vec<String> {
    let credits = track.credits.as_deref();
    let names = if track.album_artist.is_empty() {
        split(&track.artist, credits.map_or(&[], |c| &c.artists)).0
    } else {
        split(
            &track.album_artist,
            credits.map_or(&[], |c| &c.album_artists),
        )
        .0
    };
    if names.is_empty() {
        vec![String::new()]
    } else {
        names
    }
}

/// Everybody an artist tag of one value names, the guests last.
pub fn named_in(tag: &str) -> Vec<String> {
    let (mut names, guests) = split(tag, &[]);
    names.extend(guests);
    names
}

/// Everybody the song's artist tag names, the guests last.
pub fn performers(track: &Track) -> Vec<String> {
    let values = track.credits.as_deref().map_or(&[][..], |c| &c.artists);
    let (mut names, guests) = split(&track.artist, values);
    names.extend(guests);
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Credits, test_track};

    fn song(artist: &str, album_artist: &str) -> Track {
        let mut track = test_track(1);
        track.artist = artist.into();
        track.album_artist = album_artist.into();
        track
    }

    #[test]
    fn names_are_told_apart_only_where_the_tag_says_so() {
        for (tag, filed, all) in [
            ("IU", vec!["IU"], vec!["IU"]),
            ("IU; SUGA", vec!["IU", "SUGA"], vec!["IU", "SUGA"]),
            (
                "박효신 / 정재일",
                vec!["박효신", "정재일"],
                vec!["박효신", "정재일"],
            ),
            ("IU feat. SUGA", vec!["IU"], vec!["IU", "SUGA"]),
            ("IU (Feat. SUGA)", vec!["IU"], vec!["IU", "SUGA"]),
            ("IU [ft. SUGA; RM]", vec!["IU"], vec!["IU", "SUGA", "RM"]),
            (
                "아이유 featuring 슈가",
                vec!["아이유"],
                vec!["아이유", "슈가"],
            ),
            // Parts of names.
            (
                "Earth, Wind & Fire",
                vec!["Earth, Wind & Fire"],
                vec!["Earth, Wind & Fire"],
            ),
            ("AC/DC", vec!["AC/DC"], vec!["AC/DC"]),
            ("Little Feat", vec!["Little Feat"], vec!["Little Feat"]),
            ("Defeater", vec!["Defeater"], vec!["Defeater"]),
            ("Six Ft Hick", vec!["Six Ft Hick"], vec!["Six Ft Hick"]),
            ("IU (ft SUGA)", vec!["IU"], vec!["IU", "SUGA"]),
            ("feat. Nobody", vec!["feat. Nobody"], vec!["feat. Nobody"]),
            // One artist, alone and with a guest, however many blanks the tags have.
            ("The  Band", vec!["The Band"], vec!["The Band"]),
            (
                "The  Band feat. IU",
                vec!["The Band"],
                vec!["The Band", "IU"],
            ),
        ] {
            let track = song(tag, "");
            assert_eq!(filed_under(&track), filed, "{tag}");
            assert_eq!(performers(&track), all, "{tag}");
        }
    }

    #[test]
    fn several_values_are_several_names_whatever_is_in_them() {
        let mut track = song("Earth, Wind & Fire, The Emotions", "");
        track.credits = Credits {
            artists: vec!["Earth, Wind & Fire".into(), "The Emotions".into()],
            ..Credits::default()
        }
        .kept();
        assert_eq!(filed_under(&track), ["Earth, Wind & Fire", "The Emotions"]);
        // The album artist tag is what a song is filed by when it has one.
        track.album_artist = "Various Artists".into();
        assert_eq!(filed_under(&track), ["Various Artists"]);
        assert_eq!(performers(&track).len(), 2);
    }

    #[test]
    fn a_song_without_an_artist_is_filed_under_the_empty_name() {
        assert_eq!(filed_under(&song("", "")), [""]);
        assert!(performers(&song("", "")).is_empty());
        // Nothing but separators is no name.
        assert_eq!(filed_under(&song(" ; ", "")), [""]);
    }
}
