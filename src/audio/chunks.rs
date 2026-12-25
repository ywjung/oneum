//! WAV and AIFF files whose sizes are not true.
//!
//! Both are a chunk of chunks, each with its size in front, and what writes one goes
//! back at the end to fill the sizes in. A recorder that lost its power never did, a
//! program that writes to a pipe cannot, and of a file that was cut off they say more
//! than there is. The sound is all there, and other players play it; the library that
//! reads these files refuses them, or finds no sound in them. So where a size cannot be
//! true, the reader is given the one that is. The file itself is not touched.
use std::io::{Read, Result, Seek, SeekFrom};
use symphonia::core::io::MediaSource;

/// Chunks looked at before the sound is given up for not found.
const MAX_CHUNKS: usize = 64;
/// Sizes from here on are what programs write that do not know the size: the largest
/// there is, or a little less of it (or of the half of it, for those that count with a
/// sign).
const UNKNOWN: u64 = 0x7FFF_0000;

/// The file with true sizes.
struct Mended {
    inner: Box<dyn MediaSource>,
    at: u64,
    /// Where a size is, and its bytes as they should be.
    sizes: [(u64, [u8; 4]); 2],
}

impl Read for Mended {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let read = self.inner.read(buf)?;
        for (place, size) in self.sizes {
            for (at, byte) in (place..).zip(size) {
                let within = at
                    .checked_sub(self.at)
                    .and_then(|n| usize::try_from(n).ok());
                if let Some(n) = within.filter(|n| *n < read) {
                    buf[n] = byte;
                }
            }
        }
        self.at += read as u64;
        Ok(read)
    }
}

impl Seek for Mended {
    fn seek(&mut self, to: SeekFrom) -> Result<u64> {
        self.at = self.inner.seek(to)?;
        Ok(self.at)
    }
}

impl MediaSource for Mended {
    fn is_seekable(&self) -> bool {
        self.inner.is_seekable()
    }

    fn byte_len(&self) -> Option<u64> {
        self.inner.byte_len()
    }
}

/// `source` with sizes that are true, if it is a WAV or an AIFF file with others. Left
/// at its beginning.
pub(super) fn mended(mut source: Box<dyn MediaSource>) -> Box<dyn MediaSource> {
    let sizes = true_sizes(&mut *source);
    if source.rewind().is_err() {
        return source;
    }
    match sizes {
        Some(sizes) => Box::new(Mended {
            inner: source,
            at: 0,
            sizes,
        }),
        None => source,
    }
}

/// The sizes a file should have and has not: of all of it, and of the sound.
fn true_sizes(source: &mut dyn MediaSource) -> Option<[(u64, [u8; 4]); 2]> {
    if !source.is_seekable() {
        return None;
    }
    let length = source.byte_len()?;
    let mut head = [0u8; 12];
    source.read_exact(&mut head).ok()?;
    let (big_endian, sound) = match (&head[..4], &head[8..]) {
        (b"RIFF", b"WAVE") => (false, b"data"),
        (b"FORM", b"AIFF" | b"AIFC") => (true, b"SSND"),
        _ => return None,
    };
    let size_of = |bytes: [u8; 4]| match big_endian {
        true => u32::from_be_bytes(bytes),
        false => u32::from_le_bytes(bytes),
    };
    let mut at = 12;
    for _ in 0..MAX_CHUNKS {
        let (name, size) = chunk_at(source, at)?;
        let size = u64::from(size_of(size));
        if &name != sound {
            at = at.checked_add(8 + size + size % 2)?;
            continue;
        }
        let stated = u64::from(size_of([head[4], head[5], head[6], head[7]]));
        let held = length.checked_sub(at + 8)?;
        // Whether the whole ends before the sound does. (A byte that evens an odd size
        // out is often left out at the end.)
        let too_small = stated + 8 < at + 8 + size;
        let true_size = match size {
            // Nothing, and then something that is not the next chunk.
            0 if held > 0
                && !chunk_at(source, at + 8).is_some_and(|(name, size)| {
                    is_name(name) && u64::from(size_of(size)) + 8 <= held
                }) =>
            {
                held
            }
            // (Of a WAV that was cut off the reader plays what there is, and the file
            // check goes by what there should be. An AIFF it does not open.)
            _ if size > held && (too_small || size >= UNKNOWN || big_endian) => held,
            _ => size,
        };
        let too_large = big_endian && stated + 8 > length;
        if true_size == size && !too_small && !too_large {
            return None;
        }
        let bytes = |size: u64| {
            let size = u32::try_from(size).ok()?;
            Some(match big_endian {
                true => size.to_be_bytes(),
                false => size.to_le_bytes(),
            })
        };
        return Some([(4, bytes(length - 8)?), (at + 4, bytes(true_size)?)]);
    }
    None
}

/// The name and the size of the chunk at `at`.
fn chunk_at(source: &mut dyn MediaSource, at: u64) -> Option<([u8; 4], [u8; 4])> {
    source.seek(SeekFrom::Start(at)).ok()?;
    let mut head = [0u8; 8];
    source.read_exact(&mut head).ok()?;
    let (name, size) = head.split_at(4);
    Some((name.try_into().ok()?, size.try_into().ok()?))
}

/// Whether a chunk may be called that: letters, digits and spaces.
fn is_name(name: [u8; 4]) -> bool {
    name.iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b' ')
}

#[cfg(test)]
mod tests {
    use crate::audio::decoder::TrackDecoder;
    use std::path::Path;

    /// Decodes the file from `frame` on: the samples, and how long it says it is.
    fn play(path: &Path, frame: u64) -> (Vec<f32>, Option<u64>) {
        let mut decoder = TrackDecoder::open(path).expect("opens");
        let total = decoder.info().total_frames;
        if frame > 0 {
            decoder.seek(frame).expect("seeks");
        }
        let (mut all, mut packet) = (Vec::new(), Vec::new());
        while decoder.next(&mut packet).expect("decodes") {
            all.extend_from_slice(&packet);
        }
        (all, total)
    }

    /// WAV and AIFF files whose sizes were never filled in, or cannot be true, play as
    /// they would with the right ones.
    #[test]
    fn a_recording_whose_sizes_were_never_filled_in_plays() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let dir = tempfile::tempdir().unwrap();
        for (fixture, sound, big_endian) in
            [("gap_a.wav", b"data", false), ("gap_a.aiff", b"SSND", true)]
        {
            let good = std::fs::read(fixtures.join(fixture)).expect("fixture");
            let (expected, total) = play(&fixtures.join(fixture), 0);
            assert_eq!(total, Some(44_100));
            let place = 4 + (good.windows(4).position(|name| name == sound)).expect("the sound");
            let whole = good.len() as u32 - 8;
            let held = (good.len() - place - 4) as u32;
            let mut cases = vec![
                ("all of nothing", 0, 0),
                ("the sound of nothing", whole, 0),
                ("the whole of nothing", 0, held),
                ("the whole too small", 36, held),
                ("the sound larger than the whole", whole, held * 2),
                ("the largest there is", u32::MAX, u32::MAX),
                ("the largest with a sign", 0x7FFF_FFFF, 0x7FFF_FFFF),
                ("as sox writes it", 0x7FFF_F024, 0x7FFF_F000),
            ];
            if big_endian {
                cases.push(("cut off", whole * 2, held * 2));
            }
            for (what, stated, stated_sound) in cases {
                let what = format!("{fixture}, {what}");
                let mut bytes = good.clone();
                for (at, size) in [(4, stated), (place, stated_sound)] {
                    let size = match big_endian {
                        true => size.to_be_bytes(),
                        false => size.to_le_bytes(),
                    };
                    bytes[at..at + 4].copy_from_slice(&size);
                }
                let path = dir.path().join(fixture);
                std::fs::write(&path, bytes).unwrap();
                let (played, total) = play(&path, 0);
                assert!(played == expected, "{what}: plays {}", played.len() / 2);
                assert_eq!(total, Some(44_100), "{what}");
                assert!(
                    play(&path, 30_000).0 == expected[60_000..],
                    "{what}: a place"
                );
            }
        }
        // A WAV without sound stays one, whatever comes after.
        let good = std::fs::read(fixtures.join("gap_a.wav")).expect("fixture");
        let place = 4 + (good.windows(4).position(|name| name == b"data")).expect("the sound");
        let mut empty = good[..place].to_vec();
        empty.extend_from_slice(b"\0\0\0\0LIST\x04\0\0\0INFO");
        let path = dir.path().join("empty.wav");
        std::fs::write(&path, empty).unwrap();
        assert_eq!(play(&path, 0).0.len(), 0);
    }
}
