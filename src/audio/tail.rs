//! Tags after the last frame of a FLAC file.
//!
//! A FLAC file has its tags in front. Rippers that treat every format alike, and
//! editors made for MP3s, put theirs at the end all the same (an ID3v1 tag, an APE tag
//! or both), where the decoders of the time did not mind them. The library that reads
//! these files takes all there is after the beginning of the last frame for that frame,
//! finds its checksum wrong and leaves it out: up to a tenth of a second is missing at
//! the end, a gap where one song goes on into the next, and the file check calls the
//! file damaged. So for the reader the file ends where such tags begin.
use std::io::{Read, Result, Seek, SeekFrom};
use symphonia::core::io::MediaSource;

const ID3V1_BYTES: u64 = 128;
/// (Its longer form, in front of the usual one.)
const ID3V1_MORE_BYTES: u64 = 227;
const APE_FOOTER_BYTES: u64 = 32;

/// The first `len` bytes of a file.
struct Beginning {
    inner: Box<dyn MediaSource>,
    at: u64,
    len: u64,
    /// The last of them, read already. The reader looks at the end for tags as well,
    /// and of a file on a server each look is a question more before the song starts.
    last: Vec<u8>,
}

impl Read for Beginning {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let last_at = self.len - self.last.len() as u64;
        let read = match self.at.checked_sub(last_at) {
            Some(into) => {
                let into = usize::try_from(into).unwrap_or(usize::MAX);
                self.last.get(into..).unwrap_or_default().read(buf)?
            }
            None => {
                let left = usize::try_from(last_at - self.at).unwrap_or(usize::MAX);
                let most = buf.len().min(left);
                self.inner.read(&mut buf[..most])?
            }
        };
        self.at += read as u64;
        Ok(read)
    }
}

impl Seek for Beginning {
    fn seek(&mut self, to: SeekFrom) -> Result<u64> {
        let to = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::End(by) => self.len.checked_add_signed(by),
            SeekFrom::Current(by) => self.at.checked_add_signed(by),
        };
        let to = to.ok_or(std::io::ErrorKind::InvalidInput)?;
        self.at = self.inner.seek(SeekFrom::Start(to))?;
        Ok(self.at)
    }
}

impl MediaSource for Beginning {
    fn is_seekable(&self) -> bool {
        self.inner.is_seekable()
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

/// The FLAC file `source` without the tags at its end. Left at its beginning.
pub(super) fn cut_off(mut source: Box<dyn MediaSource>) -> Box<dyn MediaSource> {
    let end = frames_and_last(&mut *source);
    if source.rewind().is_err() {
        return source;
    }
    match end {
        Some((len, last)) => Box::new(Beginning {
            inner: source,
            at: 0,
            len,
            last,
        }),
        None => source,
    }
}

/// How long the file is without the tags at its end, and the last bytes of that, as far
/// as they were read.
fn frames_and_last(source: &mut dyn MediaSource) -> Option<(u64, Vec<u8>)> {
    let len = source.byte_len().filter(|_| source.is_seekable())?;
    let looked_at = len.min(ID3V1_BYTES + ID3V1_MORE_BYTES + APE_FOOTER_BYTES);
    source.seek(SeekFrom::Start(len - looked_at)).ok()?;
    let mut last = vec![0u8; looked_at as usize];
    source.read_exact(&mut last).ok()?;
    let mut tags = 0;
    // (Each kind at most once, in the order they are found in.)
    for (bytes, magic) in [
        (ID3V1_BYTES, b"TAG".as_slice()),
        (ID3V1_MORE_BYTES, b"TAG+"),
        (APE_FOOTER_BYTES, b"APETAGEX"),
    ] {
        let Some(at) = last.len().checked_sub(bytes as usize) else {
            break;
        };
        let tag = &last[at..];
        if !tag.starts_with(magic) {
            continue;
        }
        tags += bytes;
        if bytes == APE_FOOTER_BYTES {
            let number = |at: usize| {
                let bytes = tag[at..].first_chunk().copied().unwrap_or_default();
                u64::from(u32::from_le_bytes(bytes))
            };
            // The size is that of the entries and this footer; a header is said to be
            // there in the highest bit of the flags.
            tags += number(12).saturating_sub(APE_FOOTER_BYTES);
            tags += (number(20) >> 31) * APE_FOOTER_BYTES;
        }
        last.truncate(looked_at.saturating_sub(tags) as usize);
    }
    Some((len.checked_sub(tags)?, last))
}

#[cfg(test)]
mod tests {
    use crate::audio::check::check_file;
    use crate::audio::decoder::TrackDecoder;
    use crate::model::CheckVerdict;
    use std::path::Path;
    use std::sync::atomic::AtomicBool;

    fn play(path: &Path, frame: u64) -> Vec<f32> {
        let mut decoder = TrackDecoder::open(path).expect("opens");
        if frame > 0 {
            decoder.seek(frame).expect("seeks");
        }
        let (mut all, mut packet) = (Vec::new(), Vec::new());
        while decoder.next(&mut packet).expect("decodes") {
            all.extend_from_slice(&packet);
        }
        all
    }

    fn ape_tag(value: usize, header: bool) -> Vec<u8> {
        let mut entry = (value as u32).to_le_bytes().to_vec();
        entry.extend_from_slice(b"\0\0\0\0Title\0");
        entry.resize(entry.len() + value, b'x');
        let frame = |flags: u32| {
            let mut frame = b"APETAGEX\xd0\x07\0\0".to_vec();
            frame.extend_from_slice(&(entry.len() as u32 + 32).to_le_bytes());
            frame.extend_from_slice(&1u32.to_le_bytes());
            frame.extend_from_slice(&flags.to_le_bytes());
            frame.extend_from_slice(&[0; 8]);
            frame
        };
        let flags = u32::from(header) << 31;
        let mut tag = Vec::new();
        if header {
            tag.extend(frame(flags | 1 << 29));
        }
        tag.extend_from_slice(&entry);
        tag.extend(frame(flags));
        tag
    }

    /// A FLAC file with an ID3v1 or an APE tag at its end plays to its last sample.
    #[test]
    fn a_flac_file_with_tags_at_its_end_plays_to_its_end() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/gap_a.flac");
        let good = std::fs::read(&fixture).expect("fixture");
        let expected = play(&fixture, 0);
        assert_eq!(expected.len(), 2 * 44_100);
        let mut id3v1 = b"TAGA title".to_vec();
        id3v1.resize(128, 0);
        let mut longer = b"TAG+A title".to_vec();
        longer.resize(227, 0);
        let dir = tempfile::tempdir().unwrap();
        for (what, tail) in [
            ("ID3v1", id3v1.clone()),
            ("its longer form", [longer, id3v1.clone()].concat()),
            ("APE", ape_tag(40, true)),
            ("APE without a header", ape_tag(40, false)),
            ("APE with a picture", ape_tag(300_000, true)),
            ("both", [ape_tag(40, true), id3v1].concat()),
        ] {
            let path = dir.path().join("tagged.flac");
            std::fs::write(&path, [good.clone(), tail].concat()).unwrap();
            let played = play(&path, 0);
            assert!(played == expected, "{what}: plays {}", played.len() / 2);
            assert!(play(&path, 44_000) == expected[88_000..], "{what}: a place");
            let check = check_file(&path, &AtomicBool::new(false));
            let verdict = check.expect("reads").expect("not stopped").verdict;
            assert_eq!(verdict, CheckVerdict::Verified, "{what}");
        }
    }
}
