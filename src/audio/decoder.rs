//! Demuxing and decoding of one audio file: with Symphonia, for DSD with
//! [`super::dsd`], for WavPack and Monkey's Audio with [`super::blocks`].
use super::blocks::{self, Blocks};
use super::dsd::DsdDecoder;
use super::mp4_edit::{self, Trim};
use super::source::FileInMemory;
use super::{PlaybackError, PlaybackErrorKind};
use std::path::Path;
use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::{Error as SymError, SeekErrorKind};
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::well_known::{
    FORMAT_ID_ISOMP4, FORMAT_ID_MP1, FORMAT_ID_MP2, FORMAT_ID_MP3, FORMAT_ID_OGG, FORMAT_ID_WAVE,
};
use symphonia::core::formats::{
    FormatOptions, FormatReader, SeekMode, SeekTo, SeekedTo, TrackType,
};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::packet::Packet;
use symphonia::core::units::{Duration, TimeBase, Timestamp};

/// The codecs a file's audio may be in: those of the decoding library, and Opus from a
/// crate of its own (the library reads Opus out of Ogg, Matroska and MP4 files but
/// does not decode it). FLAC goes to the library's decoder but for the files that one
/// makes noise of.
fn codecs() -> &'static symphonia::core::codecs::registry::CodecRegistry {
    use symphonia::core::codecs::registry::CodecRegistry;
    static CODECS: std::sync::LazyLock<CodecRegistry> = std::sync::LazyLock::new(|| {
        let mut codecs = CodecRegistry::new();
        symphonia::default::register_enabled_codecs(&mut codecs);
        codecs.register_audio_decoder_at_tier::<super::flac_wide::WideFlac>(
            symphonia::core::common::Tier::Preferred,
        );
        // Below the library's own tier: should it bring an Opus decoder one day, that
        // one is used.
        codecs.register_audio_decoder_at_tier::<symphonia_opus::OpusDecoder>(
            symphonia::core::common::Tier::Fallback,
        );
        codecs
    });
    &CODECS
}

/// Give up on a stream after this many undecodable packets in a row.
const MAX_CONSECUTIVE_DECODE_ERRORS: u32 = 64;
/// Sample rates outside this range are a damaged header, not music.
const SAMPLE_RATE_RANGE: std::ops::RangeInclusive<u32> = 4_000..=768_000;
/// More channels than any real layout: a damaged header.
const MAX_CHANNELS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceInfo {
    pub sample_rate: u32,
    pub channels: usize,
    /// Playable frames (encoder delay/padding excluded) when the container knows it.
    pub total_frames: Option<u64>,
    /// Short codec name as reported by the decoder (e.g. "flac", "mp3", "aac").
    pub codec: String,
    /// True when the container carried encoder delay/padding information that is trimmed.
    pub has_gapless_info: bool,
    /// True when the file is played from memory (see `source.rs`).
    pub in_memory: bool,
    /// For DSD: the one-bit rate of the file (`sample_rate` is the PCM it is converted to).
    pub dsd_rate: Option<u32>,
    /// Where the channels' speakers are, where the file says (Symphonia's position
    /// bits, one for each channel in their order): see [`super::dsp::to_stereo_laid_out`].
    /// `None` where the file names no positions, and where the positions of three or
    /// more channels are those a reader counts off for a file that names none (the
    /// lowest bits, as many as there are channels): such channels are placed by
    /// their number. See `positions_named` for why, and for what is lost by it.
    pub layout: Option<u32>,
}

/// Decodes one file into PCM (or, for a track of a CUE sheet, one stretch of a file).
pub struct TrackDecoder {
    inner: Inner,
    range: Option<Range>,
    /// What was decoded last, and how much of it `next` has given: no more than
    /// [`TrackDecoder::piece`] at a time.
    held: Vec<f32>,
    given: usize,
}

/// A track of a CUE sheet: the frames of the file it is, as positions in the file.
struct Range {
    start: u64,
    end: Option<u64>,
    /// The file position of the next frame `next` gives.
    next: u64,
    /// The file's info with the track's length.
    info: SourceInfo,
}

enum Inner {
    Media(Box<MediaDecoder>),
    Dsd(Box<DsdDecoder>, SourceInfo),
    Blocks(Box<dyn Blocks>),
}

/// What a file is decoded with, by its first bytes.
enum Sort {
    Dsd,
    Blocks(blocks::Kind),
    Media,
}

/// Looks at the start of `reader` and leaves it there.
fn sort_of<R: std::io::Read + std::io::Seek>(reader: &mut R) -> Result<Sort, PlaybackError> {
    if starts_as_dsd(reader)? {
        return Ok(Sort::Dsd);
    }
    Ok(match blocks::kind_of(reader)? {
        Some(kind) => Sort::Blocks(kind),
        None => Sort::Media,
    })
}

/// How much of a file's audio its print is made of: enough that two songs do not
/// begin alike, little enough to be read from every file of a library.
const PRINT_BYTES: usize = 64 * 1024;

/// The way [`sound_print`] makes a print. Prints are kept in the library: one made
/// another way would differ from the print of the very same file made now, and a scan
/// would take a moved file for another song. So this goes up with any change to what
/// a print is made of, and the library makes its prints anew (`Db::keep_prints_of`).
/// Not those of songs whose files are gone, which cannot be made again: such songs
/// are told by size, length and tags alone from then on, and none of them is kept
/// any more for its sound (`library::scan` `sounds_held`).
pub const PRINT_VERSION: u32 = 1;

/// The most silence left out in front of what a print is made of (see
/// [`sound_print`]): a file that is silent longer has no print.
const PRINT_SILENCE_BYTES: usize = 16 * 1024 * 1024;

/// A print of the sound in a file, which stays the same when the file's tags are
/// rewritten, the file is renamed or moved: an MD5 of the first [`PRINT_BYTES`] of
/// its audio as it is stored (the packets a demuxer reads, not decoded; for DSD,
/// WavPack and Monkey's Audio the first decoded samples). Audio that begins with
/// plain silence (packets of zero bytes: unpacked PCM) is taken from where the
/// silence ends, and how long it was is part of the print: many songs begin with a
/// third of a second of nothing.
///
/// Two files with one print hold the same audio at their start: with a length that is
/// the same to the millisecond most likely the same recording, though not surely,
/// since another song can begin as one did (so a print alone links no song: see
/// `library::scan::match_relinks_unless`). How much of the audio that is depends on
/// the kind of file: about 0.37 s of a CD-quality WAV, 0.2 s of a 24/96 FLAC, 5.5 s
/// of a 96 kbps AAC. `None` for a file that cannot be read, one of a kind that is
/// not played, and a track of a CUE sheet (a stretch of a file many tracks share).
pub fn sound_print(path: &Path) -> Option<[u8; 16]> {
    use md5::{Digest as _, Md5};
    if crate::library::cue::resolve(path).is_some() {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    let mut hash = Md5::new();
    let mut taken = 0usize;
    let mut silent = 0usize;
    match sort_of(&mut file).ok()? {
        Sort::Media => {
            hash.update(b"packets");
            let mss =
                MediaSourceStream::new(after_leading_tags(Box::new(file)), Default::default());
            let mut hint = Hint::new();
            if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                hint.with_extension(ext);
            }
            let mut format = symphonia::default::get_probe()
                .probe(
                    &hint,
                    mss,
                    FormatOptions::default(),
                    MetadataOptions::default(),
                )
                .ok()?;
            let track_id = format.default_track(TrackType::Audio)?.id;
            while taken < PRINT_BYTES {
                let packet = match format.next_packet() {
                    Ok(Some(packet)) => packet,
                    // The end of the file, or of the first stream of a chained Ogg
                    // file (which its reader tells as an error): a print is made of
                    // one stream. (Reading on into the next would change the prints
                    // of such files: see `PRINT_VERSION`.)
                    Ok(None) | Err(SymError::ResetRequired) => break,
                    Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                        break;
                    }
                    // A file that could not be read to where a print ends has none:
                    // a print of the part that came would be another file's.
                    Err(_) => return None,
                };
                if packet.track_id != track_id {
                    continue;
                }
                if taken == 0 && packet.data.iter().all(|byte| *byte == 0) {
                    silent += packet.data.len();
                    if silent > PRINT_SILENCE_BYTES {
                        return None;
                    }
                    continue;
                }
                let part = &packet.data[..packet.data.len().min(PRINT_BYTES - taken)];
                hash.update(part);
                taken += part.len();
            }
        }
        Sort::Dsd | Sort::Blocks(_) => {
            hash.update(b"samples");
            drop(file);
            let mut decoder = TrackDecoder::open(path).ok()?;
            let mut samples = Vec::new();
            while taken < PRINT_BYTES {
                if !decoder.next(&mut samples).ok()? {
                    break;
                }
                if taken == 0 && samples.iter().all(|sample| *sample == 0.0) {
                    silent += samples.len() * 4;
                    if silent > PRINT_SILENCE_BYTES {
                        return None;
                    }
                    continue;
                }
                for sample in samples.iter().take((PRINT_BYTES - taken) / 4) {
                    hash.update(sample.to_le_bytes());
                    taken += 4;
                }
            }
        }
    }
    if taken == 0 {
        return None;
    }
    hash.update((silent as u64).to_le_bytes());
    hash.update((taken as u64).to_le_bytes());
    Some(hash.finalize().into())
}

/// What Symphonia decodes.
struct MediaDecoder {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    info: SourceInfo,
    /// Whether the decoder computes the checksum the file carries (see
    /// [`TrackDecoder::open_verifying`]): kept for the decoder of a chained file's
    /// next stream.
    verify: bool,
    /// The file the reader reads (see [`SharedSource`]).
    source: SharedSource,
    /// Whether the file can be gone about in. One that cannot (a server's that
    /// gives a file only from its start, as it comes) is read on in, and what has
    /// been read is gone.
    seekable: bool,
    /// How often the reader has gone to another place in the file (see [`Watched`]).
    moves: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// An Ogg file: its streams may begin at any time ([`begins_anywhere`]), and it
    /// may hold several of them, one after the other ([`MediaDecoder::next_stream`]).
    ogg: bool,
    /// Where the stream begins in its own time, as a frame. Zero but in an Ogg file
    /// that was recorded from a stream already running or cut out of a longer one:
    /// its pages go on counting from where the stream was. Everything said to the
    /// outside (positions, the length, the places sought) is counted from here. See
    /// [`begins_anywhere`].
    origin: i64,
    /// The time of the stream's first audio, in the track's own units: a seek asks
    /// its reader for no time before it (the reader would know none).
    first_time: i64,
    /// How many of the track's units of time one of the units is that its reader goes
    /// to places in: one, but in an ADPCM WAV (see [`frames_sought_in`]).
    sought_in: i64,
    /// For MPEG audio (MP3, MP2) of which nothing says where its music ends: where
    /// its reader takes the end to be, in the track's units of time. The reader finds
    /// no place after that, and marks what comes after it as padding, which it is not
    /// (see [`count_mpeg`]).
    guessed_end: Option<i64>,
    /// A chained Ogg file: the frames of music in its streams before the one that is
    /// being read (see [`MediaDecoder::next_stream`]). Zero in every other file.
    base: u64,
    /// The frames of music in the stream that is being read, where its reader says
    /// how long it is. The file's length (`info.total_frames`) in every file but a
    /// chained one.
    stream_frames: Option<u64>,
    /// Whether another stream follows the one that is being read, once that has
    /// been looked up (see [`MediaDecoder::another_stream_follows`]).
    followed: Option<bool>,
    /// How far the music has been decoded: the frame after the last one that came
    /// of a packet, counted through the file.
    reached: u64,
    /// See [`TrackDecoder::states_its_frames`].
    states_its_frames: bool,
    /// The stream's first packet (or what came of asking for it), where it was read
    /// ahead to learn `origin`: `next` gives it before it asks the reader again.
    ahead: Option<symphonia::core::errors::Result<Option<Packet>>>,
    /// True until a packet has been taken to be decoded or the reader has gone to
    /// another place: nothing of the file has been played, and the reader is where
    /// the file begins (behind the packet read ahead, where one was).
    at_start: bool,
    /// For AAC in an MP4 file and for Opus in an Ogg file: which frames of the
    /// decoded stream are the music (the readers do not act on the file's edit list,
    /// Apple's gapless note or the pre-skip themselves).
    trim: Option<Trim>,
    /// For Opus with channels that are not decoded in the standard order: where in a
    /// decoded frame each channel of the standard order is (see [`opus_channel_order`]).
    reorder: Option<&'static [usize]>,
    /// After a seek: the frame of music the output must start at. Decoded audio
    /// before it is dropped using packet timestamps. `Some(u64::MAX)` means "at end
    /// of stream".
    drop_until: Option<u64>,
    consecutive_errors: u32,
    /// Corrupt packets skipped so far (reported for diagnostics).
    skipped_packets: u32,
    /// Where (in frames of music, from the packet timestamps) the audio `next` gave
    /// last starts. Unlike a count of what was given, this stays right when a damaged
    /// packet is skipped.
    position: u64,
    /// Bytes read since the last packet that decoded (see [`Watched`]).
    since_audio: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

/// Whether a reader's stream may begin at any time, not only at zero. An Ogg file's
/// may: its pages name the time of the stream they were taken from, and a file that
/// was recorded from an internet radio already running, or cut out of a longer one,
/// begins hours in. Its reader takes that time as it is: the packets carry it, a time
/// before the first is refused when it is sought, and the track's length is given as
/// the time its last page ends at.
///
/// Where the stream begins is learnt from its first packet, which is read ahead for
/// it. (The reader names a start too, but for Vorbis that is the start of a first
/// block the decoder leaves out, and for a stream of a single page it is a guess.)
///
/// Not Matroska, though its times may begin late as well (a recording made with the
/// times of what was recorded). Nothing but its first packet says where they begin,
/// and a packet read ahead is not without effect on its reader: it keeps the frames
/// it took from the block that packet was in, and looks at them first when it is
/// told to go to another place. Such a file is played from its first frame; its
/// length is taken to be the time it ends at, and a place in it is sought by the
/// file's own time.
fn begins_anywhere(format: &dyn FormatReader) -> bool {
    format.format_info().format == FORMAT_ID_OGG
}

/// The frame the time `ts` of a track is at.
fn frame_at(time_base: Option<TimeBase>, rate: u32, ts: i64) -> i64 {
    match time_base {
        Some(tb) => {
            let num = i128::from(ts) * i128::from(tb.numer.get()) * i128::from(rate);
            (num / i128::from(tb.denom.get())) as i64
        }
        None => ts,
    }
}

/// The other way round: the last time of a track that is not after `frame`.
fn time_at(time_base: Option<TimeBase>, rate: u32, frame: i64) -> i64 {
    match time_base {
        Some(tb) => {
            let ticks = i128::from(frame) * i128::from(tb.denom.get());
            let per_tick = (i128::from(tb.numer.get()) * i128::from(rate)).max(1);
            ticks
                .div_euclid(per_tick)
                .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
        }
        None => frame,
    }
}

/// The time a packet's audio begins at: what the decoder leaves out of it at the
/// front (an encoder's lead-in) lies before.
fn audio_time(packet: &Packet) -> i64 {
    let trimmed = i64::try_from(packet.trim_start.get()).unwrap_or(0);
    packet.pts.get().saturating_add(trimmed)
}

/// The time right after a packet's audio, all of it that is decoded: where the packet
/// that follows begins.
fn end_time(packet: &Packet) -> i64 {
    let length = (packet.trim_start.get())
        .saturating_add(packet.dur.get())
        .saturating_add(packet.trim_end.get());
    let length = i64::try_from(length).unwrap_or(i64::MAX);
    packet.pts.get().saturating_add(length)
}

/// The reader's next packet of the track `id`: those of other tracks are passed over.
fn next_of(
    format: &mut dyn FormatReader,
    id: u32,
) -> symphonia::core::errors::Result<Option<Packet>> {
    loop {
        match format.next_packet()? {
            Some(packet) if packet.track_id != id => {}
            packet => return Ok(packet),
        }
    }
}

/// Opus in an Ogg file: the reader names the frames in front of the music (the
/// pre-skip) and counts them in the stream's length, and the decoder gives them as
/// audio like the rest; so does it the frames after the music in the last packet.
/// (Matroska's reader names neither: there a few milliseconds stay at both ends.)
/// `frames`: the length of the stream, the pre-skip with it.
fn opus_trim(codec: &str, stated_delay: Option<u32>, frames: Option<u64>) -> Option<Trim> {
    let delay = u64::from(stated_delay.filter(|_| codec == "opus")?);
    let valid = frames?.checked_sub(delay).filter(|n| *n > 0)?;
    Some(Trim { delay, valid })
}

/// The length of a stream that begins at the frame `origin` of its own time, where
/// its reader says it is `stated` frames long: for a stream that begins later than
/// at zero that is the time it ends at (see [`begins_anywhere`]). `None` where the
/// two make no length.
fn length_from(origin: i64, stated: Option<u64>) -> Option<u64> {
    match u64::try_from(origin) {
        Ok(begins) if begins > 0 => stated?.checked_sub(begins).filter(|n| *n > 0),
        _ => stated,
    }
}

/// How many frames one step is of what the reader is asked for in a seek. The reader
/// of WAV files takes the frame it is asked for as the number of a block: it goes as
/// many blocks into the file as frames were asked for. In PCM a block is a frame. In
/// ADPCM it is some hundreds or thousands of them, so that nearly every place lay past
/// the end of the file. Asked for the block the place is in, it stops at that block or
/// before it, and what it reads there has the right time.
fn frames_sought_in(format: &dyn FormatReader, params: &AudioCodecParameters) -> i64 {
    let wave = format.format_info().format == FORMAT_ID_WAVE;
    let frames = params.frames_per_block.filter(|_| wave).unwrap_or(1);
    i64::try_from(frames).unwrap_or(1).max(1)
}

/// Whether the file is MPEG audio and nothing else: frame after frame, each with a
/// head of its own (MP3, MP2, MP1).
fn is_mpeg(format: &dyn FormatReader) -> bool {
    matches!(
        format.format_info().format,
        FORMAT_ID_MP1 | FORMAT_ID_MP2 | FORMAT_ID_MP3
    )
}

/// How many places of an MPEG file are looked at for frames of another size than its
/// first (see [`count_mpeg`]).
const MPEG_PLACES: u64 = 16;

/// Four kilobytes of a file (or what there is) from `at` on: longer than a frame of
/// MPEG audio, so that the head of one is in them.
fn piece_at(source: &mut dyn MediaSource, at: u64) -> Option<Vec<u8>> {
    use std::io::{Read, SeekFrom};
    let mut bytes = Vec::with_capacity(4_096);
    source.seek(SeekFrom::Start(at)).ok()?;
    source.take(4_096).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// Whether an MPEG file that begins with `head` says how many frames it holds: in its
/// first frame, in one of two forms. The first is taken for that only where it tells
/// the number of bytes as well, without which the library that reads tags leaves it.
fn states_its_length(head: &[u8]) -> bool {
    let after = |name: &[u8; 4]| {
        let at = head.array_windows::<4>().position(|at| at == name)?;
        head.get(at + 4..)
    };
    let number = |bytes: &[u8], at: usize| {
        let bytes = bytes.get(at..at + 4)?.try_into().ok()?;
        Some(u32::from_be_bytes(bytes))
    };
    let xing = after(b"Xing")
        .or_else(|| after(b"Info"))
        .is_some_and(|told| {
            number(told, 0).is_some_and(|what| what & 3 == 3)
                && number(told, 4).is_some_and(|frames| frames > 0)
                && number(told, 8).is_some_and(|bytes| bytes > 0)
        });
    xing || after(b"VBRI").is_some()
}

/// How much sound a file holds that does not say it (see [`count_packets`]).
pub(crate) struct Counted {
    /// In frames (a sample of every channel).
    pub frames: u64,
    /// The bytes it is in.
    pub bytes: u64,
}

/// How much sound the MPEG file (MP3, MP2) `path` holds, counted one frame after the
/// other, where nothing else tells: the file does not say how many it holds, and they
/// are of different sizes (a variable bit rate). `None` for every other file.
///
/// The reader of such a file, and the library that reads its tags, take all of it to
/// be like its beginning. For a constant bit rate that is right. For a variable one it
/// can be wrong several times over in either direction, by what the song begins with.
/// So a few places all through the file are looked at first, which costs next to
/// nothing, and only where a frame there is of another bit rate than the first is the
/// file read through. That takes some hundredths of a second, and longer from a slow
/// drive; few files are like this, since what writes a variable bit rate nearly always
/// writes the number of frames too.
pub(crate) fn count_mpeg(path: &Path) -> Option<Counted> {
    use std::io::Seek;
    // (Not a file of a server: every place looked at there is asked for by itself.)
    if crate::model::http_address(path).is_some() {
        return None;
    }
    let mut source = after_leading_tags(Box::new(std::fs::File::open(path).ok()?));
    if states_its_length(&piece_at(&mut *source, 0)?) {
        return None;
    }
    source.rewind().ok()?;
    let source = std::sync::Arc::new(std::sync::Mutex::new(source));
    let mut decoder = MediaDecoder::over(path, source, None, false, false).ok()?;
    if !decoder.may_guess_its_length() {
        return None;
    }
    let first = decoder.format.next_packet().ok()??;
    // (Of a file of a few frames the reader does not even guess the length.)
    if decoder.guessed_end.is_some() && !decoder.has_other_mpeg_frames(&first.data)? {
        return None;
    }
    decoder.count_on(first)
}

/// How much sound the file `path` holds, counted one packet after the other: for one
/// that does not say. What writes a file without going back to its beginning (a
/// recorder, a program that hands it on to another, a download in pieces) cannot know
/// there how long it is going to be. The whole file is read, and nothing of it decoded;
/// so this is for the library, which does it once, and not for the player, which opens
/// a file for every place that is gone to.
pub(crate) fn count_packets(path: &Path) -> Option<Counted> {
    let source: Box<dyn MediaSource> = Box::new(std::fs::File::open(path).ok()?);
    let source = std::sync::Arc::new(std::sync::Mutex::new(after_leading_tags(source)));
    let mut decoder = MediaDecoder::over(path, source, None, false, false).ok()?;
    let first = match decoder.ahead.take() {
        Some(read) => read,
        None => next_of(decoder.format.as_mut(), decoder.track_id),
    };
    decoder.count_on(first.ok()??)
}

/// The most that is read through to come to a place the reader knows no way to
/// (see [`MediaDecoder::seek`]), in seconds from where the file begins. The place is
/// one before the first entry of the file's index, which is at its first key frame:
/// no more than a few seconds in.
const READ_TO_SECONDS: u64 = 30;

/// A place no further in than this many frames is read to from the beginning, where
/// the reader is there: that takes no longer than going to it. No frame of a FLAC file
/// is longer.
const NEAR_THE_START: u64 = 65_536;

/// Whether a reader that was told to go to a place says that there is none.
///
/// The reader of FLAC files says "end of file" where it means that. It looks for the
/// place by halves: it goes to the middle of the stretch the place is in and on to the
/// next frame from there, until 16 kilobytes are left. Where the middle is in the
/// file's last frame, or in what follows it (tags, zeros), no frame comes after it, and
/// it gives up, though the place is before that middle or in that frame. So it does
/// for every place in the last frame of a file whose frames are larger than half of
/// that (music in high resolution), and for all of a file of a frame or two.
fn found_nothing(error: &SymError) -> bool {
    match error {
        SymError::SeekError(SeekErrorKind::OutOfRange) => true,
        SymError::IoError(e) => e.kind() == std::io::ErrorKind::UnexpectedEof,
        _ => false,
    }
}

/// The most times a reader is asked for an earlier place after it stopped later
/// than the place it was asked for (see [`MediaDecoder::ask_earlier`]). Each time is
/// twice as far back as the one before, from a second on: that is back to the
/// beginning of any file long before this many.
const MAX_ASKS: u32 = 40;

/// How far past a place a reader is asked to go so that it lets go of what it holds
/// (see [`MediaDecoder::ask_earlier`]), in seconds: a hundred days. No file has
/// sound there, whatever length it says it has or does not say.
const FAR_SECONDS: i64 = 100 * 86_400;

/// The most streams of a chained Ogg file that are passed over on the way to a
/// place, or counted for the file's length. (Every stream passed is so much of the
/// file read: this ends by itself. A recording of a whole day is a few hundred.)
const MAX_CHAIN_STREAMS: u32 = 100_000;

/// The most bytes an Ogg page has: its header, a table of 255 lengths, and as many
/// pieces of 255 bytes.
const OGG_PAGE_MAX: u64 = 27 + 255 + 255 * 255;

/// Ogg's checksum of a page: a CRC-32 with the polynomial 0x04C11DB7, begun at zero,
/// nothing reflected, over the page with the checksum's own four bytes at zero.
fn ogg_checksum(page: &[u8]) -> u32 {
    let mut crc = 0u32;
    for (at, byte) in page.iter().enumerate() {
        let byte = if (22..26).contains(&at) { 0 } else { *byte };
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            crc = match crc & 0x8000_0000 {
                0 => crc << 1,
                _ => (crc << 1) ^ 0x04C1_1DB7,
            };
        }
    }
    crc
}

/// The serial number of the stream the Ogg page is of that `bytes` are, from their
/// first to their last. `None` where they are no page.
fn ogg_page_serial(bytes: &[u8]) -> Option<u32> {
    if bytes.get(..5)? != b"OggS\0" {
        return None;
    }
    let pieces = usize::from(*bytes.get(26)?);
    let lengths = bytes.get(27..27 + pieces)?;
    let body: usize = lengths.iter().map(|length| usize::from(*length)).sum();
    if bytes.len() != 27 + pieces + body {
        return None;
    }
    let stored = u32::from_le_bytes(bytes[22..26].try_into().ok()?);
    if ogg_checksum(bytes) != stored {
        return None;
    }
    Some(u32::from_le_bytes(bytes[14..18].try_into().ok()?))
}

/// The serial number of the stream the last page of an Ogg file is of: the page that
/// ends where the file does. `None` where the file does not end with a page, or
/// cannot be read there. Leaves `source` wherever it has read to.
fn ogg_last_serial(source: &mut dyn MediaSource) -> Option<u32> {
    use std::io::SeekFrom;
    let len = source.byte_len()?;
    let start = len.saturating_sub(OGG_PAGE_MAX);
    source.seek(SeekFrom::Start(start)).ok()?;
    let mut end = vec![0u8; usize::try_from(len - start).ok()?];
    source.read_exact(&mut end).ok()?;
    // (From the back: the first place a whole page begins at that reaches to the end.
    // What looks like the beginning of a page inside one does not add up.)
    (0..end.len())
        .rev()
        .find_map(|at| ogg_page_serial(&end[at..]))
}

/// What came of reading on in a stream without decoding it (see
/// [`MediaDecoder::read_on`]).
enum Passed {
    /// The reader stands at the packet the time asked for lies in.
    Here,
    /// The stream ended before that, and the one that follows it is being read.
    Next,
    /// The stream ended, and no other follows that is played on.
    End,
    /// The file could not be read.
    Failed(SymError),
}

fn err(kind: PlaybackErrorKind, detail: impl Into<String>) -> PlaybackError {
    PlaybackError {
        kind,
        detail: detail.into(),
    }
}

fn map_open_error(e: SymError) -> PlaybackError {
    match e {
        SymError::IoError(io) => err(
            PlaybackErrorKind::Corrupt,
            format!("io while probing: {}", io.kind()),
        ),
        SymError::Unsupported(what) => err(PlaybackErrorKind::Unsupported, what),
        other => err(PlaybackErrorKind::Corrupt, other.to_string()),
    }
}

/// The largest sample value let into the pipeline: 36 dB above full scale. No music is
/// stored that far over (float files keep a few dB of headroom at most); what is, is
/// damage, and numbers like 1e38 overflow in the rate converter and the filters.
pub(crate) const MAX_SAMPLE: f32 = 64.0;

/// Makes samples safe to compute with: what is not a number becomes silence, what is
/// absurdly large is brought down to [`MAX_SAMPLE`].
pub(crate) fn sanitize(samples: &mut [f32]) {
    for s in samples {
        if !s.is_finite() {
            *s = 0.0;
        } else if s.abs() > MAX_SAMPLE {
            *s = MAX_SAMPLE.copysign(*s);
        }
    }
}

/// What is passed on as [`SourceInfo::layout`] of the position bits a file's reader
/// gives for its `channels`: nothing where they are the lowest bits, as many as there
/// are channels, and there are more than two channels.
///
/// Those are the bits a reader makes up where it has no positions to give: for a WAV
/// file with a plain header (one that says how many channels there are and no more)
/// or with an empty mask of positions, for a CAF file without a layout or with one
/// of the many its reader does not know (four channels as two pairs, 5.0 and 7.1 as
/// ffmpeg writes them), for PCM in an MP4 or QuickTime file. It counts them off from
/// the first: front left, front right, centre, LFE, rear left and so on. That is not
/// what such files hold. Four channels are a pair in front and a pair behind in
/// practice; taken by the bits, the third would be played from the middle and the
/// fourth, as the LFE, left out. Without positions the channels are placed by their
/// number, which is taken for what is usual for that number (`dsp::to_stereo`, and
/// the virtual speakers likewise). For three and for six channels that is the same
/// as the bits say, so nothing changes for them.
///
/// The reader does not tell bits it made up from bits it read, so a file that names
/// just these positions is placed by the number of its channels too. That is a loss
/// for the few such layouts that are not the usual one for their number: a WAV file
/// whose mask is 0xF (front left, front right, centre, LFE: 3.1) is played as two
/// pairs, and one whose mask is 0xFF (7.1 with a pair between the front speakers and
/// the centre) as 7.1 with a pair at the sides.
///
/// Not caught: a WAV mask that names fewer positions than there are channels. The
/// reader fills it up above its highest bit, which gives the lowest bits only where
/// the mask began with them.
fn positions_named(bits: u32, channels: usize) -> Option<u32> {
    let counted_off = channels > 2
        && u32::try_from(channels)
            .ok()
            .and_then(|count| 1u64.checked_shl(count))
            .is_some_and(|above| u64::from(bits) + 1 == above);
    (!counted_off).then_some(bits)
}

/// The most channels Opus has in an order that is known (its surround mapping).
const OPUS_MAX_CHANNELS: usize = 8;

/// Opus with more than two channels stores them in the order Vorbis has them in (RFC
/// 7845, 5.1.1.2: front left, centre, front right, the surrounds, the LFE last), and
/// its decoder gives them as they are stored. Everything after the decoder takes the
/// channels to be in the standard order, that of their position bits (FL FR FC LFE,
/// then the surrounds: see [`SourceInfo::layout`]), which is how the library's own
/// decoders give them (its Vorbis decoder turns the same order into it).
///
/// For a file of `channels`: where in a decoded frame each channel of the standard
/// order is. `None` where there is nothing to do: one, two and four channels are
/// stored in the standard order. (Opus of more than two channels is never in another
/// order than this, and never has more than eight: the decoder refuses every channel
/// mapping but the one for mono and stereo and this one for surround sound.)
///
/// Mind this when the Opus decoder changes: it is a crate of its own
/// (`symphonia-opus`), not part of the library. Should a later version of it put the
/// channels into the standard order itself, or the library bring a decoder that does
/// (see [`codecs`]), the channels would be put out of order here. The tests of
/// surround Opus files in `tests/audio_pipeline.rs` find every channel's tone in its
/// place and fail in either case: when nobody puts the channels in order, and when
/// both do.
fn opus_channel_order(channels: usize) -> Option<&'static [usize]> {
    Some(match channels {
        // Stored as FL FC FR.
        3 => &[0, 2, 1],
        // FL FC FR RL RR.
        5 => &[0, 2, 1, 3, 4],
        // FL FC FR RL RR LFE.
        6 => &[0, 2, 1, 5, 3, 4],
        // FL FC FR SL SR RC LFE.
        7 => &[0, 2, 1, 6, 5, 3, 4],
        // FL FC FR SL SR RL RR LFE.
        8 => &[0, 2, 1, 7, 5, 6, 3, 4],
        _ => return None,
    })
}

/// Puts the channels of every frame in `samples` (interleaved, `from.len()` channels,
/// [`OPUS_MAX_CHANNELS`] at most) into another order: channel `c` of a frame becomes
/// what its channel `from[c]` was.
fn reorder_channels(samples: &mut [f32], from: &[usize]) {
    let mut decoded = [0.0f32; OPUS_MAX_CHANNELS];
    let decoded = &mut decoded[..from.len()];
    for frame in samples.chunks_exact_mut(from.len()) {
        decoded.copy_from_slice(frame);
        for (sample, &at) in frame.iter_mut().zip(from) {
            *sample = decoded[at];
        }
    }
}

/// Why a file could not be opened.
pub(crate) fn map_file_error(e: &std::io::Error) -> PlaybackError {
    match e.kind() {
        std::io::ErrorKind::NotFound => err(PlaybackErrorKind::FileMissing, "file not found"),
        kind => err(
            PlaybackErrorKind::FileUnreadable,
            format!("open failed: {kind}"),
        ),
    }
}

/// Whether the decoder can play the file at all: opens it and decodes its first packet.
/// For the scanner, to tell apart what a file's header calls by one name: AAC-LC in
/// stereo plays, HE-AAC and 5.1 AAC do not. `Err` says why not. (HE-AAC that names itself
/// AAC-LC first, for players that know no more, plays as that: without its treble.)
pub fn can_play(path: &Path) -> Result<(), PlaybackError> {
    let mut decoder = TrackDecoder::open(path)?;
    let mut first = Vec::new();
    decoder.next(&mut first).map(|_| ())
}

/// Bytes the demuxer may read without a packet of audio coming of it (when opening the
/// file, and between packets). Real files have packets every few kilobytes and their
/// largest stretch of non-audio is a cover of some megabytes; a file that has turned
/// into zeros (or a sparse file of gigabytes) would otherwise be searched to its end.
const MAX_BYTES_WITHOUT_AUDIO: u64 = 128 * 1024 * 1024;

/// The counter's value while a seek is under way: reads are not counted.
const SEEKING: u64 = u64::MAX;

/// The file a reader reads, also at hand to the decoder the reader is of. The decoder
/// looks into it past the reader now and then (at the end of an Ogg file for the
/// stream its last page is of, and with a second reader through a file of several
/// streams): only while its reader rests, and it puts the file back where the reader
/// left it.
type SharedSource = std::sync::Arc<std::sync::Mutex<Box<dyn MediaSource>>>;

fn locked(source: &SharedSource) -> std::sync::MutexGuard<'_, Box<dyn MediaSource>> {
    // (A reader that panicked in the middle of a read leaves the file as it is.)
    source.lock().unwrap_or_else(|p| p.into_inner())
}

/// A source that stops giving bytes once [`MAX_BYTES_WITHOUT_AUDIO`] have been read
/// since the counter was last reset (by a packet that decoded), and that counts how
/// often its reader goes to another place in it (`moves`: a reader that answers
/// without having gone anywhere has found nothing new, see
/// [`MediaDecoder::ask_earlier`]).
struct Watched {
    inner: SharedSource,
    since_audio: std::sync::Arc<std::sync::atomic::AtomicU64>,
    moves: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

/// The error a [`Watched`] source gives: no audio in what may be read.
fn no_audio_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "no audio in the last 128 MB of the file",
    )
}

impl std::io::Read for Watched {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::sync::atomic::Ordering;
        let read = self.since_audio.load(Ordering::Relaxed);
        if read == SEEKING {
            return locked(&self.inner).read(buf);
        }
        if read >= MAX_BYTES_WITHOUT_AUDIO {
            return Err(no_audio_error());
        }
        let n = locked(&self.inner).read(buf)?;
        self.since_audio.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

impl std::io::Seek for Watched {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        self.moves
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        locked(&self.inner).seek(to)
    }
}

impl MediaSource for Watched {
    fn is_seekable(&self) -> bool {
        locked(&self.inner).is_seekable()
    }

    fn byte_len(&self) -> Option<u64> {
        locked(&self.inner).byte_len()
    }
}

/// ID3v2 tags in front of the audio looked past before giving up (one is usual, two
/// happen; more is not music).
const MAX_LEADING_TAGS: usize = 16;

/// A source seen from `start` on.
struct FromOffset {
    inner: Box<dyn MediaSource>,
    start: u64,
}

impl std::io::Read for FromOffset {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf)
    }
}

impl std::io::Seek for FromOffset {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        use std::io::SeekFrom;
        let at = match to {
            SeekFrom::Start(n) => self
                .inner
                .seek(SeekFrom::Start(self.start.saturating_add(n)))?,
            other => self.inner.seek(other)?,
        };
        if at < self.start {
            // Not before the start of what is shown.
            self.inner.seek(SeekFrom::Start(self.start))?;
            return Ok(0);
        }
        Ok(at - self.start)
    }
}

impl MediaSource for FromOffset {
    fn is_seekable(&self) -> bool {
        self.inner.is_seekable()
    }

    fn byte_len(&self) -> Option<u64> {
        self.inner
            .byte_len()
            .map(|len| len.saturating_sub(self.start))
    }
}

/// The source with the ID3v2 tags at its start left out. Playback takes a song's tags
/// from the library and never from the demuxer, which would read every frame of a tag
/// into memory: a crafted tag of a million small frames is hundreds of megabytes there.
///
/// What the demuxers of a WAV or AIFF file and of a FLAC file trip over is mended (see
/// [`super::chunks`] and [`super::tail`]).
fn after_leading_tags(mut source: Box<dyn MediaSource>) -> Box<dyn MediaSource> {
    use std::io::{Read, Seek, SeekFrom};
    let mut start = 0u64;
    let mut header = [0u8; 10];
    for _ in 0..MAX_LEADING_TAGS {
        if source.seek(SeekFrom::Start(start)).is_err() || source.read_exact(&mut header).is_err() {
            break;
        }
        let size = &header[6..10];
        let is_tag = &header[..3] == b"ID3"
            && header[3] < 0xFF
            && header[4] < 0xFF
            && size.iter().all(|b| b & 0x80 == 0);
        if !is_tag {
            break;
        }
        let len = size.iter().fold(0u64, |n, b| n << 7 | u64::from(*b));
        let footer = if header[5] & 0x10 != 0 { 10 } else { 0 };
        start += 10 + len + footer;
    }
    if source.seek(SeekFrom::Start(start)).is_err() {
        start = 0;
        let _ = source.seek(SeekFrom::Start(0));
    }
    if start > 0 {
        source = Box::new(FromOffset {
            inner: source,
            start,
        });
    }
    match &header[..4] {
        b"RIFF" | b"FORM" => super::chunks::mended(source),
        b"fLaC" => super::tail::cut_off(source),
        _ => source,
    }
}

/// True if what `reader` holds starts like a DSD file. Leaves it at the start.
fn starts_as_dsd<R: std::io::Read + std::io::Seek>(reader: &mut R) -> Result<bool, PlaybackError> {
    let mut magic = [0u8; 4];
    let read = std::io::Read::read(reader, &mut magic).map_err(|e| map_file_error(&e))?;
    std::io::Seek::rewind(reader).map_err(|e| map_file_error(&e))?;
    Ok(read == 4 && super::dsd::is_dsd_magic(&magic))
}

/// The file once more, for what the pass that decodes it does not give (AAC's priming
/// and padding are written in tables the reader does not pass on): the file on disk,
/// or the track of a media server through a connection of its own.
fn second_look(path: &Path) -> Option<Box<dyn super::dsd::ReadSeek>> {
    match crate::model::http_address(path) {
        Some(url) => {
            let file = super::remote::RemoteFile::open(url).ok()?;
            Some(Box::new(file.into_source()))
        }
        None => Some(Box::new(std::fs::File::open(path).ok()?)),
    }
}

fn dsd_info(decoder: &DsdDecoder, in_memory: bool) -> SourceInfo {
    let info = decoder.info();
    SourceInfo {
        sample_rate: info.pcm_rate(),
        channels: info.out_channels,
        total_frames: Some(info.frames()),
        codec: "dsd".into(),
        has_gapless_info: true,
        in_memory,
        dsd_rate: Some(info.dsd_rate),
        layout: None,
    }
}

impl TrackDecoder {
    fn of(inner: Inner) -> Self {
        TrackDecoder {
            inner,
            range: None,
            held: Vec::new(),
            given: 0,
        }
    }

    /// The most samples `next` gives at a time: a quarter of a second, and at most
    /// 4,096 frames. What a file's blocks hold differs widely (a FLAC file's up to
    /// 65,535 frames, a WavPack block three seconds, a frame of Monkey's Audio
    /// twenty-seven), and the buffer between the decoder and the output holds one
    /// second: playback does not begin before a first piece is in it whole.
    fn piece(&self) -> usize {
        let info = self.info();
        (info.sample_rate as usize / 4).clamp(1, 4_096) * info.channels.max(1)
    }

    /// Opens `path`, reading from the file as decoding goes. A track of a CUE sheet
    /// (see `library::cue`) opens its stretch of the sheet's audio file.
    pub fn open(path: &Path) -> Result<Self, PlaybackError> {
        Self::open_located(path, crate::library::cue::resolve(path).as_ref())
    }

    /// Like [`TrackDecoder::open`] for a track whose stretch of a sheet's file was
    /// looked up already (`None`: the file `path` whole).
    pub fn open_located(
        path: &Path,
        segment: Option<&crate::library::cue::Segment>,
    ) -> Result<Self, PlaybackError> {
        match segment {
            Some(segment) => Self::open_file(&segment.audio)?.limited_to(segment),
            None => Self::open_file(path),
        }
    }

    fn open_file(path: &Path) -> Result<Self, PlaybackError> {
        let mut file = std::fs::File::open(path).map_err(|e| map_file_error(&e))?;
        let inner = match sort_of(&mut file)? {
            Sort::Dsd => {
                let decoder = DsdDecoder::new(Box::new(file))?;
                let info = dsd_info(&decoder, false);
                Inner::Dsd(Box::new(decoder), info)
            }
            Sort::Blocks(kind) => Inner::Blocks(blocks::open(kind, Box::new(file), false)?),
            Sort::Media => Inner::Media(Box::new(MediaDecoder::from_source(
                path,
                Box::new(file),
                None,
                false,
                false,
            )?)),
        };
        Ok(Self::of(inner))
    }

    /// Opens `path` for checking it: like [`TrackDecoder::open`], with the decoder
    /// computing the checksum the file carries for its audio (FLAC's MD5), to be
    /// compared by [`TrackDecoder::checksum_matches`] at the end.
    /// `segment`: the track's stretch of a sheet's file, looked up already (`None`: the
    /// file `path` whole).
    pub fn open_verifying(
        path: &Path,
        segment: Option<&crate::library::cue::Segment>,
    ) -> Result<Self, PlaybackError> {
        // A sheet's track is part of the file: the checksum is the whole file's.
        if let Some(segment) = segment {
            return Self::open_file(&segment.audio)?.limited_to(segment);
        }
        let mut file = std::fs::File::open(path).map_err(|e| map_file_error(&e))?;
        let inner = match sort_of(&mut file)? {
            Sort::Dsd => {
                let decoder = DsdDecoder::new(Box::new(file))?;
                let info = dsd_info(&decoder, false);
                Inner::Dsd(Box::new(decoder), info)
            }
            // These check every block against its checksum as they decode: a block
            // that fails is counted as damage (`skipped_packets`).
            Sort::Blocks(kind) => Inner::Blocks(blocks::open(kind, Box::new(file), false)?),
            Sort::Media => Inner::Media(Box::new(MediaDecoder::from_source(
                path,
                Box::new(file),
                None,
                false,
                true,
            )?)),
        };
        Ok(Self::of(inner))
    }

    /// After decoding a file opened with [`TrackDecoder::open_verifying`] to its end:
    /// whether the checksum it carries matches the decoded audio. `None` when it
    /// carries none (or the format has none).
    pub fn checksum_matches(&mut self) -> Option<bool> {
        if self.range.is_some() {
            return None;
        }
        match &mut self.inner {
            Inner::Media(m) => m.decoder.finalize().verify_ok,
            Inner::Dsd(..) | Inner::Blocks(_) => None,
        }
    }

    /// Opens a file that is being loaded into memory (memory playback).
    pub fn open_in_memory(file: FileInMemory) -> Result<Self, PlaybackError> {
        let path = file.path().to_path_buf();
        // The same bytes once more, for what a second pass over the file gives (see
        // `second_look`): from memory, not from where the file came from.
        let again = file.share().into_source();
        let mut source = file.into_source();
        let inner = match sort_of(&mut source)? {
            Sort::Dsd => {
                let decoder = DsdDecoder::from_memory(source)?;
                let info = dsd_info(&decoder, true);
                Inner::Dsd(Box::new(decoder), info)
            }
            Sort::Blocks(kind) => Inner::Blocks(blocks::open(kind, Box::new(source), true)?),
            Sort::Media => Inner::Media(Box::new(MediaDecoder::from_source(
                &path,
                Box::new(source),
                Some(Box::new(again)),
                true,
                false,
            )?)),
        };
        Ok(Self::of(inner))
    }

    /// Opens a track of a media server on the network (see `remote.rs`): read into
    /// memory while it plays when it fits there (the second value then tells when all
    /// of it is), and as it comes otherwise.
    pub fn open_remote(
        file: super::remote::RemoteFile,
    ) -> Result<(Self, Option<super::source::LoadCompletion>), PlaybackError> {
        Self::open_remote_within(file, super::source::Budget::global())
    }

    /// [`TrackDecoder::open_remote`] with the memory it may take given.
    pub fn open_remote_within(
        file: super::remote::RemoteFile,
        budget: &std::sync::Arc<super::source::Budget>,
    ) -> Result<(Self, Option<super::source::LoadCompletion>), PlaybackError> {
        let (decoder, kept) = Self::open_remote_keeping(file, budget)?;
        Ok((decoder, kept.map(|file| file.completion())))
    }

    /// [`TrackDecoder::open_remote_within`], with a handle to the file in memory
    /// where it was taken there (for whoever opens the same track again).
    pub fn open_remote_keeping(
        file: super::remote::RemoteFile,
        budget: &std::sync::Arc<super::source::Budget>,
    ) -> Result<(Self, Option<super::source::FileInMemory>), PlaybackError> {
        match file.into_memory(budget) {
            Ok(in_memory) => {
                let kept = in_memory.share();
                Ok((Self::open_in_memory(in_memory)?, Some(kept)))
            }
            Err(file) => {
                let name = file.name();
                let mut source = file.into_source();
                let inner = match sort_of(&mut source)? {
                    Sort::Dsd => {
                        let decoder = DsdDecoder::new(Box::new(source))?;
                        let info = dsd_info(&decoder, false);
                        Inner::Dsd(Box::new(decoder), info)
                    }
                    Sort::Blocks(kind) => {
                        Inner::Blocks(blocks::open(kind, Box::new(source), false)?)
                    }
                    Sort::Media => Inner::Media(Box::new(MediaDecoder::from_source(
                        &name,
                        Box::new(source),
                        None,
                        false,
                        false,
                    )?)),
                };
                Ok((Self::of(inner), None))
            }
        }
    }

    /// Plays only `segment` of the file, if given (a track of a CUE sheet, for a decoder
    /// opened from the sheet's file in memory).
    pub fn within(
        self,
        segment: Option<&crate::library::cue::Segment>,
    ) -> Result<Self, PlaybackError> {
        match segment {
            Some(segment) => self.limited_to(segment),
            None => Ok(self),
        }
    }

    /// Plays only `segment` of the file: from its first frame (sought to exactly) to
    /// the frame before the next track's first.
    fn limited_to(mut self, segment: &crate::library::cue::Segment) -> Result<Self, PlaybackError> {
        let rate = self.info().sample_rate;
        let start = segment.start_frame(rate);
        // Not beyond the end of the file (a sheet may say the next track starts later
        // than the file lasts).
        let file_frames = self.info().total_frames;
        let end = segment
            .end_frame(rate)
            .map(|end| file_frames.map_or(end, |total| end.min(total)));
        if start > 0 {
            self.seek_file(start)?;
        }
        let mut info = self.info().clone();
        info.total_frames = end.or(file_frames).map(|end| end.saturating_sub(start));
        self.range = Some(Range {
            start,
            end,
            next: start,
            info,
        });
        Ok(self)
    }

    pub fn info(&self) -> &SourceInfo {
        if let Some(range) = &self.range {
            return &range.info;
        }
        match &self.inner {
            Inner::Media(m) => &m.info,
            Inner::Dsd(_, info) => info,
            Inner::Blocks(b) => b.info(),
        }
    }

    /// Seeks so that the next decoded frame is `frame` (in source frames). Seeking past
    /// the end leaves the decoder at end of stream.
    pub fn seek(&mut self, frame: u64) -> Result<(), PlaybackError> {
        let Some(range) = &self.range else {
            return self.seek_file(frame);
        };
        let target = range.start.saturating_add(frame);
        let target = range.end.map_or(target, |end| target.min(end));
        self.seek_file(target)?;
        if let Some(range) = &mut self.range {
            range.next = target;
        }
        Ok(())
    }

    fn seek_file(&mut self, frame: u64) -> Result<(), PlaybackError> {
        self.held.clear();
        self.given = 0;
        match &mut self.inner {
            Inner::Media(m) => m.seek(frame),
            Inner::Dsd(d, _) => d.seek(frame),
            Inner::Blocks(b) => b.seek(frame),
        }
    }

    /// Decodes the next stretch into `out` (cleared first) as interleaved f32 at the
    /// source channel count. Returns `Ok(false)` at end of stream.
    pub fn next(&mut self, out: &mut Vec<f32>) -> Result<bool, PlaybackError> {
        out.clear();
        if self.given >= self.held.len() {
            self.given = 0;
            let mut held = std::mem::take(&mut self.held);
            let more = self.next_whole(&mut held);
            self.held = held;
            if !more? {
                self.held.clear();
                return Ok(false);
            }
        }
        let end = (self.given + self.piece()).min(self.held.len());
        out.extend_from_slice(&self.held[self.given..end]);
        self.given = end;
        Ok(true)
    }

    /// What the file gives next, however much that is.
    fn next_whole(&mut self, out: &mut Vec<f32>) -> Result<bool, PlaybackError> {
        if let Some(range) = &self.range
            && range.end.is_some_and(|end| range.next >= end)
        {
            out.clear();
            return Ok(false);
        }
        let more = match &mut self.inner {
            Inner::Media(m) => m.next(out)?,
            Inner::Dsd(d, _) => d.next(out)?,
            Inner::Blocks(b) => b.next(out)?,
        };
        let Some(range) = &mut self.range else {
            return Ok(more);
        };
        if !more {
            return Ok(false);
        }
        let channels = range.info.channels.max(1);
        // Where this audio is in the file: from the packet timestamps (a damaged packet
        // that was skipped leaves a hole a count would not see); DSD has no packets to
        // skip and is counted, and so are the formats decoded block by block (a
        // damaged block of theirs is given as silence of its length).
        let at = match &self.inner {
            Inner::Media(m) => m.position,
            Inner::Dsd(..) | Inner::Blocks(_) => range.next,
        };
        if let Some(end) = range.end {
            let left = end.saturating_sub(at) as usize;
            out.truncate(left.saturating_mul(channels).min(out.len()));
        }
        range.next = at + (out.len() / channels) as u64;
        Ok(!out.is_empty())
    }

    /// Whether the file states its length in frames. A Matroska file does not: it names
    /// a time, up to which its last packet may not reach.
    pub(crate) fn states_its_frames(&self) -> bool {
        match &self.inner {
            Inner::Media(m) => m.states_its_frames,
            Inner::Dsd(..) | Inner::Blocks(_) => true,
        }
    }

    /// Corrupt packets skipped so far (reported for diagnostics).
    pub fn skipped_packets(&self) -> u32 {
        match &self.inner {
            Inner::Media(m) => m.skipped_packets,
            Inner::Dsd(..) => 0,
            Inner::Blocks(b) => b.damaged(),
        }
    }

    /// For playback: the last frames of a DSD file depend on what follows it, so they
    /// are held when the file runs out (`next` says "end", [`TrackDecoder::holds_tail`]
    /// says there is more) until [`TrackDecoder::finish`] is told what follows. Other
    /// files are not affected.
    pub fn defer_tail(&mut self) {
        if let Inner::Dsd(d, _) = &mut self.inner {
            d.defer_tail(true);
        }
    }

    /// True when frames are held for [`TrackDecoder::finish`].
    pub fn holds_tail(&self) -> bool {
        matches!(&self.inner, Inner::Dsd(d, _) if d.holds_tail())
    }

    /// The held frames, into `out`: computed on into `following` when it is DSD that
    /// continues this file (which then starts from where this one leaves off), with
    /// silence otherwise.
    pub fn finish(
        &mut self,
        following: Option<&mut TrackDecoder>,
        out: &mut Vec<f32>,
    ) -> Result<(), PlaybackError> {
        out.clear();
        let Inner::Dsd(d, _) = &mut self.inner else {
            return Ok(());
        };
        let next = following.and_then(|f| match &mut f.inner {
            Inner::Dsd(next, _) => Some(next.as_mut()),
            Inner::Media(_) | Inner::Blocks(_) => None,
        });
        d.finish(next, out)
    }
}

impl MediaDecoder {
    /// `again`: the same file to read a second time, if the caller has it at hand
    /// (see `second_look`).
    fn from_source(
        path: &Path,
        source: Box<dyn MediaSource>,
        again: Option<Box<dyn super::dsd::ReadSeek>>,
        in_memory: bool,
        verify: bool,
    ) -> Result<Self, PlaybackError> {
        let source: SharedSource =
            std::sync::Arc::new(std::sync::Mutex::new(after_leading_tags(source)));
        let mut decoder = Self::over(path, source, again, in_memory, verify)?;
        decoder.learn_whole_length(path)?;
        if decoder.may_guess_its_length()
            && decoder.seekable
            && let Some(count) = count_mpeg(path)
        {
            decoder.info.total_frames = Some(count.frames);
            decoder.stream_frames = Some(count.frames);
        }
        Ok(decoder)
    }

    /// A decoder of what `source` holds from where it stands (at its beginning) on.
    fn over(
        path: &Path,
        source: SharedSource,
        again: Option<Box<dyn super::dsd::ReadSeek>>,
        in_memory: bool,
        verify: bool,
    ) -> Result<Self, PlaybackError> {
        let seekable = locked(&source).is_seekable();
        let since_audio = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let moves = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let watched = Watched {
            inner: std::sync::Arc::clone(&source),
            since_audio: std::sync::Arc::clone(&since_audio),
            moves: std::sync::Arc::clone(&moves),
        };
        let mss = MediaSourceStream::new(Box::new(watched), Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let mut format = symphonia::default::get_probe()
            .probe(
                &hint,
                mss,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .map_err(|e| match e {
                // An unrecognised container is reported as an I/O "end of stream" by the probe.
                SymError::IoError(_) | SymError::Unsupported(_) => {
                    err(PlaybackErrorKind::Unsupported, "unrecognised container")
                }
                other => map_open_error(other),
            })?;
        let track = format
            .default_track(TrackType::Audio)
            .ok_or_else(|| err(PlaybackErrorKind::Unsupported, "no audio track"))?;
        let track_id = track.id;
        let time_base = track.time_base;
        // An MP4 file written in pieces may say that it has no length at all, and its
        // reader then gives that, or the length of the first piece.
        let untold = format.format_info().format == FORMAT_ID_ISOMP4
            && (format.media_info().duration).is_some_and(|length| length.get() == 0);
        let stated_frames = track.num_frames.filter(|_| !untold);
        // The track's length in the time it is counted in (the units of `time_base`).
        let stated_length = (track.duration.filter(|_| !untold)).map(|length| length.get());
        let stated_delay = track.delay;
        // (Of an MP3 that says how many frames it holds and nothing of a lead-in, its
        // reader says that it has one of no length.)
        let has_gapless_info = match is_mpeg(format.as_ref()) {
            true => track.delay.is_some_and(|frames| frames > 0),
            false => track.delay.is_some() || track.padding.is_some(),
        };
        let Some(CodecParameters::Audio(params)) = track.codec_params.clone() else {
            return Err(err(PlaybackErrorKind::Unsupported, "not an audio stream"));
        };
        let decoder = codecs()
            .make_audio_decoder(
                &params,
                &AudioDecoderOptions::default().gapless(true).verify(verify),
            )
            .map_err(|e| match e {
                SymError::Unsupported(what) => err(PlaybackErrorKind::Unsupported, what),
                other => err(PlaybackErrorKind::Unsupported, other.to_string()),
            })?;
        let sample_rate = params
            .sample_rate
            .filter(|r| SAMPLE_RATE_RANGE.contains(r))
            .ok_or_else(|| err(PlaybackErrorKind::Unsupported, "unusable sample rate"))?;
        let channels = params
            .channels
            .as_ref()
            .map(|c| c.count())
            .filter(|c| (1..=MAX_CHANNELS).contains(c))
            .ok_or_else(|| err(PlaybackErrorKind::Unsupported, "unusable channel layout"))?;
        let layout = match &params.channels {
            Some(symphonia::core::audio::Channels::Positioned(positions)) => {
                u32::try_from(positions.bits())
                    .ok()
                    .and_then(|bits| positions_named(bits, channels))
            }
            _ => None,
        };
        // Where the stream begins in its own time: from its first packet, where that
        // can be another time than zero.
        let ogg = begins_anywhere(format.as_ref());
        let sought_in = frames_sought_in(format.as_ref(), &params);
        let guessed_end = (is_mpeg(format.as_ref()) && !has_gapless_info)
            .then(|| stated_frames.and_then(|frames| i64::try_from(frames).ok()))
            .flatten();
        let ahead = ogg.then(|| next_of(format.as_mut(), track_id));
        let first_time = match &ahead {
            Some(Ok(Some(packet))) => Some(audio_time(packet)),
            _ => None,
        };
        // (A stream that begins before zero is counted from zero, as it always was:
        // what lies before is played, and is no part of the length.)
        let origin = first_time.map_or(0, |time| frame_at(time_base, sample_rate, time).max(0));
        // A container that knows only its own length (Matroska): the frames from that.
        let total_frames = stated_frames.or_else(|| {
            let media = format.media_info();
            let (base, length) = (media.time_base?, media.duration?);
            let frames =
                i128::from(length.get()) * i128::from(base.numer.get()) * i128::from(sample_rate)
                    / i128::from(base.denom.get());
            u64::try_from(frames).ok().filter(|f| *f > 0)
        });
        let total_frames = length_from(origin, total_frames);
        let codec = decoder.codec_info().short_name.to_string();
        let reorder = (codec == "opus")
            .then(|| opus_channel_order(channels))
            .flatten();
        // The track's own length in frames, the priming and the padding with it: as
        // its reader counts it, which it does where the track's time is counted in
        // frames; else from the track's length in the time it is counted in, rounded
        // up, and by one unit more where a unit is longer than a frame (a length
        // written in milliseconds is right to the millisecond). Not the length of
        // the file as a whole, which the frames come from where the track names
        // none: in an MP4 file that is the length of the edit, the music alone.
        let own_frames = stated_frames.or_else(|| {
            let (base, length) = (time_base?, stated_length?);
            let frames_in = u128::from(base.numer.get()) * u128::from(sample_rate);
            let units = u128::from(base.denom.get());
            let frames = (u128::from(length) * frames_in).div_ceil(units) + frames_in / units;
            u64::try_from(frames).ok()
        });
        // AAC's priming and padding: the reader passes them on as audio. What the file
        // says about them is read here and applied while decoding.
        let trim = (codec == "aac" && !has_gapless_info)
            .then(|| again.or_else(|| second_look(path)))
            .flatten()
            .and_then(|file| mp4_edit::read(std::io::BufReader::new(file), sample_rate))
            // A note that claims more music than the track holds is wrong about the
            // length shown and sought in: the track's own length (less the priming) wins.
            .map(
                |trim| match own_frames.map(|n| n.saturating_sub(trim.delay)) {
                    Some(held) if held > 0 && trim.valid > held => Trim {
                        valid: held,
                        ..trim
                    },
                    _ => trim,
                },
            );
        let trim = trim.or_else(|| opus_trim(&codec, stated_delay, total_frames));
        let (total_frames, has_gapless_info) = match trim {
            Some(trim) => (Some(trim.valid), true),
            None => (total_frames, has_gapless_info),
        };
        Ok(Self {
            format,
            decoder,
            track_id,
            time_base,
            info: SourceInfo {
                sample_rate,
                channels,
                total_frames,
                codec,
                has_gapless_info,
                in_memory,
                dsd_rate: None,
                layout,
            },
            verify,
            source,
            seekable,
            moves,
            ogg,
            origin,
            first_time: first_time.unwrap_or(i64::MIN),
            sought_in,
            guessed_end,
            base: 0,
            stream_frames: total_frames,
            followed: None,
            states_its_frames: stated_frames.is_some(),
            reached: 0,
            ahead,
            at_start: true,
            trim,
            reorder,
            drop_until: None,
            consecutive_errors: 0,
            skipped_packets: 0,
            position: 0,
            since_audio,
        })
    }

    /// Seeks so that the next decoded frame is `frame` (in frames of music). Seeking past
    /// the end leaves the decoder at end of stream.
    ///
    /// The reader is positioned a little before the target and the surplus is dropped by
    /// timestamp while decoding. This gives codecs that need a warm-up packet after a
    /// reset (Vorbis, MP3 bit reservoir) valid audio at the target.
    fn seek(&mut self, frame: u64) -> Result<(), PlaybackError> {
        // A seek may read far to find its place (an MP3 without a table of contents is
        // walked frame by frame): what it reads does not count as reading without audio.
        self.since_audio
            .store(SEEKING, std::sync::atomic::Ordering::Relaxed);
        let result = self.seek_inner(frame);
        self.since_audio
            .store(0, std::sync::atomic::Ordering::Relaxed);
        result
    }

    fn seek_inner(&mut self, frame: u64) -> Result<(), PlaybackError> {
        let rate = self.info.sample_rate;
        let preroll = u64::from(rate) / 8;
        let mut streams_passed = 0;
        // Where the place is in the stream that is read, and the time to ask the reader
        // for (with the earliest it knows). In a file of several streams (a chained Ogg
        // file) the streams before the one the place is in are passed over first.
        let (in_stream, time, floor) = loop {
            // (A place in a stream before the one that is read is out of the reader's
            // reach: it goes forward from stream to stream and never back. Nothing asks
            // for one: a song is begun anew by a decoder of its own.)
            let Some(in_stream) = frame.checked_sub(self.base) else {
                self.end();
                return Ok(());
            };
            // Positions are counted in the music; the decoded stream has the priming in
            // front, and begins where the stream's own time does.
            let decoded = in_stream.saturating_add(self.trim.map_or(0, |t| t.delay));
            let from = i64::try_from(decoded.saturating_sub(preroll))
                .ok()
                .and_then(|from| self.origin.checked_add(from));
            // (A place further on than a time can be written is past any end.)
            let Some(from) = from else {
                self.end();
                return Ok(());
            };
            // (Not before the stream's first audio, whatever the rounding to the track's
            // units of time makes of the frame: a reader refuses a time before the first
            // it knows.)
            let floor = time_at(self.time_base, rate, self.origin).max(self.first_time);
            let time = time_at(self.time_base, rate, from).max(floor);
            if !self.ogg {
                break (in_stream, time, floor);
            }
            let passed = match self.stream_frames {
                // At the end of the stream or past it: on to the one that follows, if
                // one does.
                Some(length) if in_stream >= length => self.skip_stream(),
                Some(_) => break (in_stream, time, floor),
                // Nothing says where the stream ends. A reader that cannot go back
                // reads on until it is at the place, and so does one that would read on
                // into a stream that follows: neither says how long the stream it left
                // was, and the place would be lost count of. They are read on here.
                None => {
                    if self.seekable && !self.another_stream_follows()? {
                        // (The stream runs to the end of the file: the reader finds
                        // the place, or that there is none.)
                        break (in_stream, time, floor);
                    }
                    self.read_on(Some(time))
                }
            };
            match passed {
                Passed::Here => {
                    self.drop_until = Some(frame);
                    return Ok(());
                }
                Passed::Next if streams_passed < MAX_CHAIN_STREAMS => streams_passed += 1,
                Passed::Next | Passed::End => {
                    self.end();
                    return Ok(());
                }
                Passed::Failed(error) => return self.could_not_seek(error),
            }
        };
        // A place in the first moments is come to by reading on from the beginning,
        // where the reader still is. (There may be no other way: see
        // `found_nothing` for a FLAC file of one frame or two. The readers of Ogg
        // files find every place.)
        if self.at_start && !self.ogg && in_stream < NEAR_THE_START {
            self.drop_until = Some(frame);
            return Ok(());
        }
        // After the end the reader has guessed it finds nothing: read on from there, to
        // ten frames before the place (a frame may begin in the ones before it, and the
        // smaller they are the more of them it reaches back over).
        if let Some(end) = self.guessed_end.filter(|end| time > *end) {
            let passed = match self.ask(end) {
                Ok(_) => {
                    self.decoder.reset();
                    self.read_on(Some(time.saturating_sub(10 * 1_152).max(end)))
                }
                Err(error) => Passed::Failed(error),
            };
            return match passed {
                Passed::Here => {
                    self.drop_until = Some(frame);
                    Ok(())
                }
                Passed::Next | Passed::End => {
                    self.end();
                    Ok(())
                }
                Passed::Failed(error) => self.could_not_seek(error),
            };
        }
        let mut answer = self.ask(time);
        // A reader that went to the place, or before it, is done: the rest is read up
        // to the frame below. One that did not is asked for places before it, where
        // there are any and it can go back (see `ask_earlier`).
        if time > floor && self.seekable && self.came_late(&answer, time, in_stream) {
            answer = self.ask_earlier(time, floor, answer);
        }
        match answer {
            Ok(sought) => {
                self.decoder.reset();
                // The packet read ahead is still the next one where the reader stands
                // right behind it: a reader that cannot go back (its source does not
                // seek) reads on from where it is, and the place asked for may lie in
                // that very packet. Anywhere else the reader gives what comes next.
                if !self.behind_ahead(&sought) {
                    self.ahead = None;
                    self.at_start = false;
                }
                self.drop_until = Some(frame);
                Ok(())
            }
            // The reader finds no such place though the file is longer and has not
            // been read into yet: a place before the first entry of the file's
            // index (a Matroska file whose index names the key frames of its
            // pictures begins it at the first of them, which need not be where the
            // sound begins). There is no way there but from the beginning of the
            // file, which is where the reader still is: the place is read to.
            Err(SymError::SeekError(SeekErrorKind::OutOfRange)) if self.reads_to(in_stream) => {
                self.drop_until = Some(frame);
                Ok(())
            }
            Err(error) => self.could_not_seek(error),
        }
    }

    /// What a seek comes to that the reader refused or failed at.
    fn could_not_seek(&mut self, error: SymError) -> Result<(), PlaybackError> {
        match error {
            // Out of range or unseekable, or past the last audio there is (the end
            // of the file, the damage after it): played from the end, the track
            // finishes, as a read there would.
            SymError::SeekError(_) => {
                self.end();
                Ok(())
            }
            SymError::IoError(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::InvalidData
                ) =>
            {
                self.end();
                Ok(())
            }
            // The reader ran out of the stream it was looking in, into one that
            // follows it: the place was said to lie in a stream that is shorter than
            // it says. There is no such place.
            SymError::ResetRequired => {
                self.end();
                Ok(())
            }
            // The place cannot be read (a server that does not answer, a drive that
            // went away): the track could not be read, not one that has ended.
            SymError::IoError(e) => Err(err(
                PlaybackErrorKind::FileUnreadable,
                format!("seek failed: {}", e.kind()),
            )),
            other => Err(err(PlaybackErrorKind::Corrupt, other.to_string())),
        }
    }

    /// Tells the reader to go to `time` of the track: where it went, or why not.
    fn ask(&mut self, time: i64) -> symphonia::core::errors::Result<SeekedTo> {
        let mut sought = self.format.seek(
            SeekMode::Accurate,
            SeekTo::Timestamp {
                ts: Timestamp::new(time / self.sought_in),
                track_id: self.track_id,
            },
        )?;
        if self.sought_in > 1 {
            let went = sought.actual_ts.get().saturating_mul(self.sought_in);
            sought.actual_ts = Timestamp::new(went);
        }
        Ok(sought)
    }

    /// Whether the reader stands right behind the packet read ahead after a seek:
    /// that packet is then still the next one.
    fn behind_ahead(&self, sought: &SeekedTo) -> bool {
        match &self.ahead {
            Some(Ok(Some(packet))) => sought.actual_ts.get() == end_time(packet),
            _ => false,
        }
    }

    /// Whether the reader, asked for `time` on the way to a place `in_stream` frames
    /// into the stream it reads, did not come to it though it is there: it stopped
    /// later than it was asked to, and says so; or it found nothing, for a place
    /// before the end of the stream.
    ///
    /// The reader of Matroska files does both. Told to go to a time past the file's
    /// first cluster (the stretches of some seconds the sound is kept in, each with
    /// an entry in the index), it goes to the right cluster, takes the cluster's time
    /// for zero, passes over every block of it as lying before the place, and stops
    /// at the first block of the cluster after it; in the last cluster it comes to
    /// the end of the file and finds nothing. The reader of FLAC files finds nothing
    /// near the end either (see [`found_nothing`]), and does not always know where
    /// that is: asked for a place a little before, it does find it.
    fn came_late(
        &self,
        answer: &symphonia::core::errors::Result<SeekedTo>,
        time: i64,
        in_stream: u64,
    ) -> bool {
        match answer {
            Ok(sought) => sought.actual_ts.get() > time && !self.behind_ahead(sought),
            Err(SymError::SeekError(SeekErrorKind::OutOfRange)) => {
                self.stream_frames.is_some_and(|length| in_stream < length)
            }
            Err(error) if found_nothing(error) => {
                self.stream_frames.is_none_or(|length| in_stream < length)
            }
            Err(_) => false,
        }
    }

    /// How often the reader has gone to another place in its source so far.
    fn moves(&self) -> u64 {
        self.moves.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// After the reader `came_late` for `time` (`first` is what it answered): asks it
    /// for earlier and earlier times, down to `floor` (where the stream begins),
    /// until it stops at `time` or before it. From there the place sought is read
    /// to, which is exact whatever the reader stopped at. The answer to go on with.
    /// Only for a reader whose source can be gone back in: one that reads a source
    /// as it comes has no earlier place to go to, and what it reads while it looks
    /// for one is lost.
    ///
    /// The first step back is as far as the reader stopped after the place, and no
    /// less than a second; each one after it twice as far, so that the place it
    /// stops at is not much further back than it has to be, and the asking ends
    /// after a few times (and, whatever a reader does, after [`MAX_ASKS`]). The last
    /// time asked for is the beginning of the stream. A reader that found nothing
    /// (it stopped nowhere, late or not) is asked no further back than
    /// [`READ_TO_SECONDS`]: one that walks through a file to find a place walks to
    /// the end of a file cut short every time.
    ///
    /// A reader that stopped somewhere is first asked for the earlier time as it
    /// is, and looked at while it answers. One that names the same place again
    /// without having gone anywhere in its source knows no way back: it finds a
    /// place by reading on from where it is (a Matroska file without an index), and
    /// nothing is to be had from it by asking again. It is left where it is, which
    /// is where it first stopped, and nothing has been read for it.
    ///
    /// One that did go somewhere and still names the late place holds on to the
    /// block it stopped at. That is the reader of Matroska files with an index: it
    /// gives that block as its answer to any earlier time, and the blocks of the
    /// place it was sent to after it. Before it is asked again it is asked for a
    /// time far past the place ([`FAR_SECONDS`]), which it does not find: looking
    /// for it, it lets go of what it holds (and is put back where it was). Readers
    /// that hold nothing say at once that there is no such place.
    ///
    /// Where no time asked for brings the reader to the place or before it, it is
    /// left where it stopped last, after the place: what lies between is not to be
    /// had. Where it never stopped anywhere, its answer stands that it found nothing.
    fn ask_earlier(
        &mut self,
        time: i64,
        floor: i64,
        first: symphonia::core::errors::Result<SeekedTo>,
    ) -> symphonia::core::errors::Result<SeekedTo> {
        let rate = self.info.sample_rate;
        let second = time_at(self.time_base, rate, i64::from(rate)).max(1);
        let far = time.saturating_add(second.saturating_mul(FAR_SECONDS));
        let mut back = match &first {
            Ok(sought) => sought.actual_ts.get().saturating_sub(time).max(second),
            Err(_) => second,
        };
        // Whether the reader is known to go to the places it is asked for.
        let mut goes = first.is_err();
        let mut last = first;
        // The time the reader was last asked for that it stopped at something for.
        let mut stopped = last.is_ok().then_some(time);
        for _ in 0..MAX_ASKS {
            let earlier = time.saturating_sub(back).max(floor);
            if last.is_ok() {
                if !goes {
                    let before = self.moves();
                    match self.ask(earlier) {
                        Ok(sought) if sought.actual_ts.get() <= time => return Ok(sought),
                        Ok(sought) if self.moves() == before => return Ok(sought),
                        Ok(_) => goes = true,
                        Err(error) if found_nothing(&error) => goes = true,
                        Err(error) => return Err(error),
                    }
                }
                if self.ask(far).is_ok() {
                    // A file with sound that far on: what its reader holds now is
                    // not known, and nothing is read on from it.
                    self.at_start = false;
                    return Err(SymError::SeekError(SeekErrorKind::OutOfRange));
                }
            }
            last = self.ask(earlier);
            match &last {
                Ok(sought) if sought.actual_ts.get() <= time => return last,
                Ok(_) => stopped = Some(earlier),
                Err(error) if found_nothing(error) => {
                    let far_back = back >= second.saturating_mul(READ_TO_SECONDS as i64);
                    if stopped.is_none() && far_back {
                        break;
                    }
                }
                Err(_) => return last,
            }
            if earlier == floor {
                break;
            }
            back = back.saturating_mul(2);
        }
        match (&last, stopped) {
            // (Its last answer was that it found nothing: back to where it stopped.)
            (Err(_), Some(late)) => self.ask(late),
            _ => last,
        }
    }

    /// Whether a place `in_stream` frames into the stream that is read is come to by
    /// reading on from where the reader is, after it refused to go there: with the
    /// reader still at the beginning, for a place before the end of the stream as far
    /// as that is known, and not far in (see [`READ_TO_SECONDS`]; a reader that was
    /// at the end of a file cut short gives nothing more, and the track ends).
    fn reads_to(&self, in_stream: u64) -> bool {
        self.at_start
            && self.stream_frames.is_none_or(|length| in_stream < length)
            && in_stream < READ_TO_SECONDS * u64::from(self.info.sample_rate)
    }

    /// Leaves the decoder at the end of the stream.
    fn end(&mut self) {
        self.ahead = None;
        self.drop_until = Some(u64::MAX);
    }

    /// Whether the file goes on with another stream after the one that is read (a
    /// chained Ogg file: see `next_stream`): its last page is of a stream this
    /// reader does not have. Looked up once for a stream, at the end of the file.
    /// (A file whose streams all have one serial number, which Ogg forbids, is not
    /// told this way. `Err`: the file could not be put back where the reader left
    /// it.)
    fn another_stream_follows(&mut self) -> Result<bool, PlaybackError> {
        use std::io::{Seek, SeekFrom};
        if let Some(known) = self.followed {
            return Ok(known);
        }
        let last = {
            let mut source = locked(&self.source);
            match source.stream_position() {
                Ok(at) => {
                    let serial = ogg_last_serial(&mut **source);
                    source.seek(SeekFrom::Start(at)).map_err(|e| {
                        err(
                            PlaybackErrorKind::FileUnreadable,
                            format!("seek failed: {}", e.kind()),
                        )
                    })?;
                    serial
                }
                Err(_) => None,
            }
        };
        let followed = last.is_some_and(|serial| {
            let mut streams = self.format.tracks().iter();
            streams.all(|track| track.id != serial)
        });
        self.followed = Some(followed);
        Ok(followed)
    }

    /// A chained Ogg file (see `next_stream`) is as long as all of its streams
    /// together, and its reader tells the length of the first alone. Where the file
    /// is one, a second reader goes through it from stream to stream without
    /// decoding (see `skip_stream`: a few reads for a stream that says how long it
    /// is, and all of a stream that does not, which the last stream of a recording
    /// that was cut off is). What is said of the file's length is then the length of
    /// all its streams, which is what positions in it are counted through.
    ///
    /// Not in a file of a server: every place looked at there is asked of the
    /// server for itself, or waited for until the file has come. Such a file is said
    /// to be as long as its first stream, as every chained file was. It is played to
    /// its end and gone to places in all the same, but the place shown stops at that
    /// length. The same holds where the look through the file fails.
    fn learn_whole_length(&mut self, path: &Path) -> Result<(), PlaybackError> {
        use std::io::{Seek, SeekFrom};
        if !self.ogg || !self.seekable || crate::model::http_address(path).is_some() {
            return Ok(());
        }
        if !self.another_stream_follows()? {
            return Ok(());
        }
        let Ok(at) = locked(&self.source).stream_position() else {
            return Ok(());
        };
        let rewound = locked(&self.source).rewind().is_ok();
        let whole = rewound
            .then(|| Self::over(path, self.source.clone(), None, false, false).ok())
            .flatten()
            .and_then(|mut second| second.frames_to_the_end());
        // Back to where this decoder's reader left the file, whatever came of it.
        let back = locked(&self.source).seek(SeekFrom::Start(at));
        back.map_err(|e| {
            err(
                PlaybackErrorKind::FileUnreadable,
                format!("seek failed: {}", e.kind()),
            )
        })?;
        if let Some(frames) = whole.filter(|frames| *frames > 0) {
            self.info.total_frames = Some(frames);
        }
        Ok(())
    }

    /// Counts the sound in the packet `first` and all that follow it.
    fn count_on(&mut self, first: Packet) -> Option<Counted> {
        // (All frames of an MPEG file are as long as the first. What its reader takes
        // for padding, see `guessed_end`, it does not count to their length.)
        let each = is_mpeg(self.format.as_ref()).then_some(first.dur);
        let (mut end, mut bytes) = (0, 0);
        let mut next = Ok(Some(first));
        // (Whatever is wrong at the end of the file, the music ends there.)
        while let Ok(Some(packet)) = next {
            let length = i64::try_from(each.unwrap_or(packet.dur).get()).unwrap_or(i64::MAX);
            end = packet.pts.get().saturating_add(length);
            bytes += packet.data.len() as u64;
            self.since_audio
                .store(0, std::sync::atomic::Ordering::Relaxed);
            next = next_of(self.format.as_mut(), self.track_id);
        }
        let end = frame_at(self.time_base, self.info.sample_rate, end);
        Some(Counted {
            frames: u64::try_from(end).ok()?,
            bytes,
        })
    }

    /// Whether the length of the file may be a guess of its reader's: MPEG audio of
    /// which nothing says where its music ends (see [`count_mpeg`]).
    fn may_guess_its_length(&self) -> bool {
        is_mpeg(self.format.as_ref()) && !self.info.has_gapless_info
    }

    /// Whether an MPEG file whose first frame is `first`, and which does not say how
    /// many frames it holds, has frames of another bit rate (see [`count_mpeg`]).
    /// Leaves the file as it was. `None` where it cannot be read.
    fn has_other_mpeg_frames(&self, first: &[u8]) -> Option<bool> {
        use std::io::{Seek, SeekFrom};
        let first: [u8; 4] = first.get(..4)?.try_into().ok()?;
        // The same kind of sound, and what else an encoder writes the same into every
        // head: everything but the checksum bit, the bit rate, the padding, the
        // private bit and how the two channels were joined.
        let alike = |head: &[u8]| {
            let differs = [0xFFu8, 0xFE, 0x0C, 0xCF];
            (head.iter().zip(first).zip(differs)).all(|((a, b), mask)| (a ^ b) & mask == 0)
        };
        let rate_of = |head: &[u8]| head[2] >> 4;
        let mut source = locked(&self.source);
        let length = source.byte_len()?;
        let back = source.stream_position().ok()?;
        let varies = (0..MPEG_PLACES).any(|place| {
            let piece = piece_at(&mut **source, length / MPEG_PLACES * place);
            piece.is_some_and(|bytes| {
                (bytes.array_windows::<4>())
                    .filter(|head| alike(*head) && (1..15).contains(&rate_of(*head)))
                    .any(|head| rate_of(head) != rate_of(&first))
            })
        });
        source.seek(SeekFrom::Start(back)).ok()?;
        Some(varies)
    }

    /// The frames of music in the file from its beginning to the end of its last
    /// stream that is played (see `next_stream`), found without decoding, by a
    /// decoder that is made for nothing else. `None` where the file cannot be read
    /// through.
    fn frames_to_the_end(&mut self) -> Option<u64> {
        for _ in 0..MAX_CHAIN_STREAMS {
            match self.skip_stream() {
                // (What may be read without a packet being decoded is counted anew
                // for every stream: nothing is decoded here.)
                Passed::Next => self
                    .since_audio
                    .store(0, std::sync::atomic::Ordering::Relaxed),
                Passed::End => return Some(self.reached),
                Passed::Here | Passed::Failed(_) => return None,
            }
        }
        None
    }

    /// A time shortly before the end of the stream that is read (an eighth of a
    /// second before it, or the stream's beginning), where its length is known:
    /// asked for that, a reader goes to the stream's last packets.
    fn near_the_end(&self) -> Option<i64> {
        let rate = self.info.sample_rate;
        let decoded = (self.stream_frames?).checked_add(self.trim.map_or(0, |t| t.delay))?;
        let before = decoded.saturating_sub(u64::from(rate) / 8);
        let frame = self.origin.checked_add(i64::try_from(before).ok()?)?;
        let floor = time_at(self.time_base, rate, self.origin).max(self.first_time);
        Some(time_at(self.time_base, rate, frame).max(floor))
    }

    /// Leaves the stream that is read for the one that follows it, without decoding
    /// what is left of it: for a place in a later stream of a chained Ogg file, and
    /// to learn how long such a file is. Where the stream says how long it is and
    /// the source can be gone about in, the reader is sent to the stream's end
    /// first, and only the last packets are read; else all of them are.
    fn skip_stream(&mut self) -> Passed {
        self.at_start = false;
        if self.seekable
            && let Some(end) = self.near_the_end()
        {
            match self.ask(end) {
                Ok(_) => self.ahead = None,
                // The reader went on into the stream that follows by itself.
                Err(SymError::ResetRequired) => {
                    self.ahead = None;
                    return self.enter_next(&[None, None]);
                }
                // No such place, says the reader, of the end of its own stream:
                // the stream is read through from where the reader stands.
                Err(SymError::SeekError(_)) => {}
                Err(error) => return Passed::Failed(error),
            }
        }
        self.read_on(None)
    }

    /// Reads on in the stream that is read, without decoding: to the packet the time
    /// `until` of the stream lies in, which is then the next one decoded; or, with
    /// no time to stop at or where the stream ends before it, into the stream that
    /// follows.
    ///
    /// This is how a reader that cannot go back finds a place too, and it is done
    /// here in its stead where the stream may end before the place: the reader
    /// would go on into the next stream without a word of how long the one it left
    /// was, and what is played from there could not be told its place in the file.
    fn read_on(&mut self, until: Option<i64>) -> Passed {
        self.at_start = false;
        // The last two packets read: the last, and the one before it.
        let mut last: [Option<Packet>; 2] = [None, None];
        loop {
            let read = match self.ahead.take() {
                Some(read) => read,
                None => next_of(self.format.as_mut(), self.track_id),
            };
            match read {
                Ok(Some(packet)) => {
                    // (As a reader looks for a place: the first packet that reaches
                    // to the time. A reader of Vorbis goes back by what its decoder
                    // needs before that; here the packet before is decoded for it.)
                    let reaches = (packet.pts.get())
                        .saturating_add(i64::try_from(packet.dur.get()).unwrap_or(i64::MAX));
                    if until.is_some_and(|time| reaches >= time) {
                        // Where packets were passed over, the decoder begins anew;
                        // where none was, it goes on from what it decoded last.
                        if let Some(before) = &last[0] {
                            self.decoder.reset();
                            if self.laps() {
                                let _ = self.decoder.decode(before);
                            }
                        }
                        self.ahead = Some(Ok(Some(packet)));
                        return Passed::Here;
                    }
                    last = [Some(packet), last[0].take()];
                }
                Err(SymError::ResetRequired) => return self.enter_next(&last),
                Ok(None) => {
                    self.count_to_the_end(&last);
                    return Passed::End;
                }
                Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    self.count_to_the_end(&last);
                    return Passed::End;
                }
                Err(error) => return Passed::Failed(error),
            }
        }
    }

    /// Whether the decoder makes the sound of a packet of that packet and the one
    /// before it (Vorbis: its blocks overlap), so that the first packet after a
    /// reset gives nothing.
    fn laps(&self) -> bool {
        self.info.codec == "vorbis"
    }

    /// The stream that is read was left without all of it being decoded. Its music
    /// counts as reaching to where decoding it would have come to: where its last
    /// packet ends, as `next` counts it. That packet is decoded for it (`last`: it
    /// and the one before it, where they were read), since what a decoder gives of
    /// a stream's last packet differs: one leaves out what the file marks as
    /// padding, another gives the packet whole. Where no packet of the stream was
    /// read, it counts as long as it is said to be.
    fn count_to_the_end(&mut self, last: &[Option<Packet>; 2]) {
        let rate = self.info.sample_rate;
        let mut frames = self.stream_frames.unwrap_or(0);
        if let Some(packet) = &last[0] {
            self.decoder.reset();
            if self.laps()
                && let Some(before) = &last[1]
            {
                let _ = self.decoder.decode(before);
            }
            let given = match self.decoder.decode(packet) {
                Ok(audio) => audio.frames() as u64,
                Err(_) => packet.dur.get(),
            };
            let begins = frame_at(self.time_base, rate, audio_time(packet));
            let ends = u64::try_from(begins.saturating_sub(self.origin))
                .unwrap_or(0)
                .saturating_add(given);
            frames = match self.trim {
                Some(trim) => ends.saturating_sub(trim.delay).min(trim.valid),
                None => ends,
            };
        }
        self.reached = self.reached.max(self.base.saturating_add(frames));
    }

    /// The reader has come to the stream after the one that was read, of which
    /// `last` are the last packets read (see `count_to_the_end`).
    fn enter_next(&mut self, last: &[Option<Packet>; 2]) -> Passed {
        self.count_to_the_end(last);
        if self.next_stream() {
            Passed::Next
        } else {
            Passed::End
        }
    }

    /// A chained Ogg file is one stream after another in one file (a recording of an
    /// internet radio is one: every song a stream of its own, with its own headers),
    /// and its reader says so where the next of them begins. That stream is played
    /// on as the same song, by a decoder of its own, where it has the sample rate
    /// and the number of channels of the one before. Where it has not, the song ends
    /// there, as it does where either changes inside a stream: one song is played at
    /// one rate. `false`: the song ends.
    ///
    /// Positions are counted through the file: a stream begins where the music of
    /// the one before it ended (`base`). The reader knows one stream at a time, the
    /// one it reads, and goes from each to the next only: a place in a later stream
    /// is come to through the streams before it (`seek_inner`), and the length of
    /// the file is that of all of them (`learn_whole_length`).
    fn next_stream(&mut self) -> bool {
        let Some(track) = self.format.default_track(TrackType::Audio) else {
            return false;
        };
        let Some(CodecParameters::Audio(params)) = track.codec_params.clone() else {
            return false;
        };
        let (track_id, time_base) = (track.id, track.time_base);
        let (stated_frames, stated_delay) = (track.num_frames, track.delay);
        let channels = params.channels.as_ref().map(|c| c.count());
        if params.sample_rate != Some(self.info.sample_rate) || channels != Some(self.info.channels)
        {
            return false;
        }
        let options = AudioDecoderOptions::default()
            .gapless(true)
            .verify(self.verify);
        let Ok(decoder) = codecs().make_audio_decoder(&params, &options) else {
            return false;
        };
        let codec = decoder.codec_info().short_name;
        // The stream begins where the one before it ended, whatever time its own
        // pages count from: its first packet says which.
        let ahead = next_of(self.format.as_mut(), track_id);
        let first_time = match &ahead {
            Ok(Some(packet)) => Some(audio_time(packet)),
            _ => None,
        };
        self.origin = first_time.map_or(0, |time| frame_at(time_base, self.info.sample_rate, time));
        self.first_time = first_time.unwrap_or(i64::MIN);
        self.base = self.reached;
        let frames = length_from(self.origin, stated_frames);
        self.trim = opus_trim(codec, stated_delay, frames);
        self.stream_frames = self.trim.map(|trim| trim.valid).or(frames);
        self.followed = None;
        self.reorder = (codec == "opus")
            .then(|| opus_channel_order(self.info.channels))
            .flatten();
        self.decoder = decoder;
        self.track_id = track_id;
        self.time_base = time_base;
        self.ahead = Some(ahead);
        self.at_start = false;
        true
    }

    /// Decodes the next packet into `out` (cleared first) as interleaved f32 at the source
    /// channel count. Returns `Ok(false)` at end of stream. Damaged packets are skipped.
    fn next(&mut self, out: &mut Vec<f32>) -> Result<bool, PlaybackError> {
        out.clear();
        loop {
            if self.drop_until == Some(u64::MAX) {
                return Ok(false);
            }
            let read = match self.ahead.take() {
                Some(read) => read,
                None => self.format.next_packet(),
            };
            self.at_start = false;
            let packet = match read {
                Ok(Some(mut p)) => {
                    if self.guessed_end.is_some() {
                        p.trim_end = Duration::ZERO;
                    }
                    p
                }
                Ok(None) => return Ok(false),
                Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Ok(false);
                }
                // Far past the last audio there is only damage: the track ends there.
                Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::InvalidData => {
                    tracing::debug!("{e}: ending the track");
                    return Ok(false);
                }
                // The next stream of a chained file begins here.
                Err(SymError::ResetRequired) => {
                    if self.next_stream() {
                        continue;
                    }
                    return Ok(false);
                }
                Err(SymError::IoError(e)) => {
                    return Err(err(
                        PlaybackErrorKind::FileUnreadable,
                        format!("read failed: {}", e.kind()),
                    ));
                }
                Err(other) => return Err(err(PlaybackErrorKind::Corrupt, other.to_string())),
            };
            if packet.track_id != self.track_id {
                continue;
            }
            match self.decoder.decode(&packet) {
                Ok(buf) => {
                    self.consecutive_errors = 0;
                    self.since_audio
                        .store(0, std::sync::atomic::Ordering::Relaxed);
                    let channels = buf.spec().channels().count();
                    if channels != self.info.channels || buf.spec().rate() != self.info.sample_rate
                    {
                        return Err(err(
                            PlaybackErrorKind::Unsupported,
                            "stream parameters change mid-file",
                        ));
                    }
                    let frames = buf.frames();
                    if frames == 0 {
                        continue;
                    }
                    buf.copy_to_vec_interleaved::<f32>(out);
                    // Here, where `out` holds what was decoded of this packet and
                    // nothing else, every frame once: before frames are left out
                    // below (the priming, what lies before the place sought).
                    if let Some(from) = self.reorder {
                        reorder_channels(out, from);
                    }
                    // Float files can carry NaN/infinity; those would poison the
                    // resampler and every gain stage after it.
                    sanitize(out);
                    // First frame of this buffer in the decoded stream (what the decoder
                    // trimmed of the encoder delay itself included), counted from where
                    // the stream begins.
                    let time = audio_time(&packet);
                    let mut start = frame_at(self.time_base, self.info.sample_rate, time)
                        .saturating_sub(self.origin);
                    if let Some(trim) = self.trim {
                        // Keep what lies inside the music: after the priming, before
                        // the padding.
                        let first = i64::try_from(trim.delay).unwrap_or(i64::MAX);
                        let end =
                            first.saturating_add(i64::try_from(trim.valid).unwrap_or(i64::MAX));
                        if start >= end {
                            out.clear();
                            return Ok(false);
                        }
                        let buffer_end = start.saturating_add(frames as i64);
                        if buffer_end > end {
                            out.truncate((end - start) as usize * channels);
                        }
                        if buffer_end <= first {
                            out.clear();
                            continue;
                        }
                        if start < first {
                            out.drain(..(first - start) as usize * channels);
                            start = first;
                        }
                    }
                    // In the music's frames (the stream has the priming in front),
                    // counted through the file: after the streams before this one.
                    let delay = self.trim.map_or(0, |t| i64::try_from(t.delay).unwrap_or(0));
                    let mut start = i64::try_from(self.base)
                        .unwrap_or(i64::MAX)
                        .saturating_add(start.saturating_sub(delay));
                    let left = (out.len() / channels) as i64;
                    let end = u64::try_from(start.saturating_add(left)).unwrap_or(0);
                    self.reached = self.reached.max(end);
                    if let Some(target) = self.drop_until {
                        let target = i64::try_from(target).unwrap_or(i64::MAX);
                        if start.saturating_add(left) <= target {
                            out.clear();
                            continue;
                        }
                        if start < target {
                            out.drain(..(target - start) as usize * channels);
                            start = target;
                        }
                        self.drop_until = None;
                    }
                    if out.is_empty() {
                        continue;
                    }
                    self.position = u64::try_from(start).unwrap_or(0);
                    return Ok(true);
                }
                Err(SymError::DecodeError(_)) | Err(SymError::IoError(_)) => {
                    self.consecutive_errors += 1;
                    self.skipped_packets += 1;
                    if self.consecutive_errors > MAX_CONSECUTIVE_DECODE_ERRORS {
                        return Err(err(
                            PlaybackErrorKind::Corrupt,
                            "too many undecodable packets",
                        ));
                    }
                }
                Err(SymError::ResetRequired) => return Ok(false),
                Err(other) => return Err(err(PlaybackErrorKind::Corrupt, other.to_string())),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MediaDecoder, frame_at, length_from, time_at};
    use super::{opus_channel_order, positions_named, reorder_channels, sanitize};
    use symphonia::core::io::MediaSource;
    use symphonia::core::units::TimeBase;

    /// A frame is turned into the last time of its track that is not after it, in
    /// whatever the track counts time in, also before zero; and a stream that begins
    /// later than at zero is as long as from there to the time it is said to end at.
    #[test]
    fn frames_and_a_tracks_times_are_turned_into_each_other() {
        let frames = TimeBase::try_new(1, 44_100);
        let halves = TimeBase::try_new(1, 88_200);
        let millis = TimeBase::try_new(1, 1_000);
        assert!(frames.is_some() && halves.is_some() && millis.is_some());
        for frame in [-5, 0, 1, 441, 480_077, i64::from(u32::MAX) * 7] {
            assert_eq!(time_at(frames, 44_100, frame), frame);
            assert_eq!(time_at(None, 44_100, frame), frame);
            assert_eq!(time_at(halves, 44_100, frame), frame * 2);
            assert_eq!(frame_at(halves, 44_100, frame * 2), frame);
        }
        // Milliseconds hold 44.1 frames each.
        for (frame, time) in [(0, 0), (44, 0), (45, 1), (441, 10), (440, 9), (-1, -1)] {
            assert_eq!(time_at(millis, 44_100, frame), time, "{frame}");
        }
        for frame in 0..2_000 {
            let time = time_at(millis, 44_100, frame);
            assert!(frame_at(millis, 44_100, time) <= frame);
            // (The millisecond after it begins after the frame does.)
            assert!((time + 1) * 44_100 > frame * 1_000);
        }
        // Nothing overflows at the ends of what a number holds.
        assert_eq!(time_at(halves, 44_100, i64::MAX), i64::MAX);
        assert_eq!(time_at(halves, 44_100, i64::MIN), i64::MIN);

        assert_eq!(length_from(0, Some(44_160)), Some(44_160));
        assert_eq!(length_from(0, Some(0)), Some(0));
        assert_eq!(length_from(0, None), None);
        assert_eq!(length_from(480_000, Some(524_160)), Some(44_160));
        assert_eq!(length_from(480_000, None), None);
        // An end before the beginning is no length.
        assert_eq!(length_from(480_000, Some(480_000)), None);
        assert_eq!(length_from(480_000, Some(100)), None);
        // (Before zero: a later stream of a chained file, taken as it is said.)
        assert_eq!(length_from(-1_024, Some(44_160)), Some(44_160));
    }

    /// A file that is read as it comes and cannot be gone back in (a server's that
    /// takes no requests for a part of a file).
    struct OneWay(std::fs::File);

    impl std::io::Read for OneWay {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.0.read(buf)
        }
    }

    impl std::io::Seek for OneWay {
        fn seek(&mut self, _: std::io::SeekFrom) -> std::io::Result<u64> {
            Err(std::io::ErrorKind::Unsupported.into())
        }
    }

    impl MediaSource for OneWay {
        fn is_seekable(&self) -> bool {
            false
        }

        fn byte_len(&self) -> Option<u64> {
            None
        }
    }

    /// The first packet of an Ogg file is read when the file is opened (to learn
    /// when its stream begins). A place sought right after, as playback does, may
    /// lie in that packet, and a reader that cannot go back reads on from behind
    /// it: the packet is then played first, not lost. What comes from any place is
    /// what comes there when the file is played through.
    #[test]
    fn a_place_at_the_beginning_is_found_in_an_ogg_file_that_cannot_be_gone_back_in() {
        let open = |name: &str| {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(name);
            let file = OneWay(std::fs::File::open(&path).expect("fixture"));
            MediaDecoder::from_source(&path, Box::new(file), None, false, false).expect("opens")
        };
        let rest = |mut decoder: MediaDecoder| {
            let (mut all, mut out) = (Vec::new(), Vec::new());
            while decoder.next(&mut out).expect("decodes") {
                all.extend_from_slice(&out);
            }
            all
        };
        // (Vorbis gives the same samples wherever its decoding began a few packets
        // earlier; Opus only where it began at the beginning, which is the case
        // looked at here: a place less than an eighth of a second in, for which
        // the reader is asked for the very beginning.)
        let places: [(&str, &[usize]); 2] = [
            ("gap_a.ogg", &[1, 100, 1_023, 1_024, 3_000, 5_512, 20_000]),
            ("gap_a.opus", &[1, 100, 959, 960, 1_500, 5_999]),
        ];
        for (name, frames) in places {
            let whole = rest(open(name));
            assert!(whole.len() > 2 * 44_100, "{name}");
            for &frame in frames {
                let mut decoder = open(name);
                decoder.seek(frame as u64).expect("seeks");
                assert!(rest(decoder) == whole[frame * 2..], "{name} from {frame}");
            }
        }
    }

    /// A chained Ogg file (two files one after the other) that is read as it comes:
    /// a place in its second stream is come to through the first, which the decoder
    /// reads on in by itself without decoding it. (The reader, asked for the place,
    /// read on into the second stream and said only that it was in another stream
    /// now: the song could not be played.) What comes from a place is what comes
    /// there when the file is played through.
    #[test]
    fn a_place_in_a_later_stream_is_found_in_a_file_that_cannot_be_gone_back_in() {
        let fixture = |name: &str| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(name)
        };
        let open = |path: &std::path::Path| {
            let file = OneWay(std::fs::File::open(path).expect("opens"));
            MediaDecoder::from_source(path, Box::new(file), None, false, false).expect("opens")
        };
        let rest = |mut decoder: MediaDecoder| {
            let (mut all, mut out) = (Vec::new(), Vec::new());
            while decoder.next(&mut out).expect("decodes") {
                all.extend_from_slice(&out);
            }
            all
        };
        let from = |path: &std::path::Path, frame: usize| {
            let mut decoder = open(path);
            decoder.seek(frame as u64).expect("seeks");
            rest(decoder)
        };
        let dir = tempfile::tempdir().expect("temp dir");
        for (a, b) in [("gap_a.ogg", "gap_b.ogg"), ("gap_a.opus", "gap_b.opus")] {
            let (a, b) = (fixture(a), fixture(b));
            let chained = dir.path().join(a.file_name().expect("a name"));
            let bytes = [
                std::fs::read(&a).expect("fixture"),
                std::fs::read(&b).expect("fixture"),
            ]
            .concat();
            std::fs::write(&chained, bytes).expect("written");
            let (first, second) = (rest(open(&a)), rest(open(&b)));
            let whole = rest(open(&chained));
            assert!(whole == [first.clone(), second.clone()].concat());
            let begins = first.len() / 2;
            // In the first stream: the rest of it, and the second.
            for into in [1, 3_000, 20_000, begins - 1] {
                let heard = from(&chained, into);
                let expected = [from(&a, into), second.clone()].concat();
                assert!(heard == expected, "{}: from {into}", a.display());
            }
            // In the second, and at its very beginning.
            for into in [0, 1, 3_000, 20_000, second.len() / 2 - 1] {
                let heard = from(&chained, begins + into);
                let expected = match into {
                    0 => second.clone(),
                    _ => from(&b, into),
                };
                assert_eq!(heard.len(), expected.len(), "{}: {into}", b.display());
                assert!(heard == expected, "{}: from {into}", b.display());
            }
            // Past the end: nothing, and no error.
            assert!(from(&chained, whole.len() / 2 + 9).is_empty());
        }
    }

    /// A file that counts what its reader does with it: the bytes read, and how often
    /// it was sent to another place.
    struct Counted {
        file: std::fs::File,
        read: std::sync::Arc<std::sync::atomic::AtomicU64>,
        sent: std::sync::Arc<std::sync::atomic::AtomicU64>,
    }

    impl std::io::Read for Counted {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.file.read(buf)?;
            self.read
                .fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
            Ok(n)
        }
    }

    impl std::io::Seek for Counted {
        fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
            // (Asking where the file stands is not being sent anywhere.)
            if to != std::io::SeekFrom::Current(0) {
                self.sent.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            self.file.seek(to)
        }
    }

    impl MediaSource for Counted {
        fn is_seekable(&self) -> bool {
            true
        }

        fn byte_len(&self) -> Option<u64> {
            self.file.metadata().ok().map(|meta| meta.len())
        }
    }

    /// `bytes` (a Matroska file) with the element named `id` made into one that says
    /// nothing (a "Void" of the same length). The element is where its name stands
    /// first in the file, or `last` (the index is at the end of the file, and the
    /// table of contents at the beginning names it too).
    fn matroska_without(bytes: &mut [u8], id: &[u8], last: bool) {
        let mut places = bytes.windows(id.len());
        let found = match last {
            true => places.rposition(|window| window == id),
            false => places.position(|window| window == id),
        };
        let at = found.expect("the element");
        let whole = id.len() + 1 + usize::from(bytes[at + id.len()] & 0x7F);
        bytes[at] = 0xEC;
        bytes[at + 1] = 0x80 | (whole - 2) as u8;
        bytes[at + 2..at + whole].fill(0);
    }

    /// A reader that stops after the time it was asked for is asked for earlier
    /// times, which helps where it knows a way there (see `ask_earlier`). It does
    /// not where the reader finds a place by reading on: a Matroska file without an
    /// index whose packets do not say how long they are is such a file. Its reader
    /// stops at the first packet that begins after the time asked for, which is
    /// before the place sought (the time asked for is an eighth of a second before
    /// it). It is left there: asked again, it read the rest of the file for every
    /// time it was asked and stopped one packet later each time, after the place;
    /// and from a source that cannot be gone back in, what it read was gone, and
    /// the song with it.
    #[test]
    fn a_reader_that_only_reads_on_is_not_asked_for_earlier_places() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};
        const RATE: usize = 48_000;
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/clusters_48k.mka");
        let mut bytes = std::fs::read(&fixture).expect("fixture");
        // No index, and no length of a packet.
        matroska_without(&mut bytes, &[0x1C, 0x53, 0xBB, 0x6B], true);
        matroska_without(&mut bytes, &[0x23, 0xE3, 0x83], false);
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("read_on.mka");
        std::fs::write(&path, &bytes).expect("written");
        let rest = |mut decoder: MediaDecoder| {
            let (mut all, mut out) = (Vec::new(), Vec::new());
            while decoder.next(&mut out).expect("decodes") {
                all.extend_from_slice(&out);
            }
            all
        };
        let whole = {
            let file = OneWay(std::fs::File::open(&fixture).expect("fixture"));
            rest(
                MediaDecoder::from_source(&fixture, Box::new(file), None, false, false)
                    .expect("opens"),
            )
        };
        assert_eq!(whole.len(), 4 * RATE * 2);
        for frame in [1_234usize, RATE + 77, 2 * RATE + 30_000, 4 * RATE - 100] {
            // From a file that can be gone about in: nothing is read twice, and the
            // reader is sent nowhere.
            let (read, sent) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
            let file = Counted {
                file: std::fs::File::open(&path).expect("opens"),
                read: read.clone(),
                sent: sent.clone(),
            };
            let mut decoder = MediaDecoder::from_source(&path, Box::new(file), None, false, false)
                .expect("opens");
            let before = (read.load(Ordering::Relaxed), sent.load(Ordering::Relaxed));
            decoder.seek(frame as u64).expect("seeks");
            let after = (read.load(Ordering::Relaxed), sent.load(Ordering::Relaxed));
            assert_eq!(after.1, before.1, "from {frame}: sent to another place");
            assert!(
                after.0 - before.0 <= bytes.len() as u64,
                "from {frame}: {} bytes read of a file of {}",
                after.0 - before.0,
                bytes.len()
            );
            assert!(rest(decoder) == whole[frame * 2..], "from {frame}");
            // And as it comes.
            let file = OneWay(std::fs::File::open(&path).expect("opens"));
            let mut decoder = MediaDecoder::from_source(&path, Box::new(file), None, false, false)
                .expect("opens");
            decoder.seek(frame as u64).expect("seeks");
            assert!(
                rest(decoder) == whole[frame * 2..],
                "as it comes, from {frame}"
            );
        }
    }

    /// Positions counted off from the first, as a reader makes them up for a file
    /// that names none, are not passed on as the file's own; positions that can
    /// only have been read from a file are.
    #[test]
    fn positions_a_reader_made_up_from_the_number_of_channels_are_not_passed_on() {
        // The lowest bits, as many as there are channels.
        for channels in 3..=8usize {
            let bits = (1u32 << channels) - 1;
            assert_eq!(positions_named(bits, channels), None, "{channels}");
        }
        assert_eq!(positions_named(0x03FF_FFFF, 26), None);
        assert_eq!(positions_named(u32::MAX, 32), None);
        // Layouts files do name, as WAV masks: four channels with a rear pair and
        // with a side pair, 5.1 with a side pair, 7.1, 6.1; 2.1 and 5.0.
        for (bits, channels) in [
            (0x33, 4),
            (0x603, 4),
            (0x60F, 6),
            (0x63F, 8),
            (0x70F, 7),
            (0xB, 3),
            (0x37, 5),
        ] {
            assert_eq!(positions_named(bits, channels), Some(bits), "{bits:#x}");
        }
        // One and two channels are left as they are: there is nothing to place.
        assert_eq!(positions_named(0x1, 1), Some(0x1));
        assert_eq!(positions_named(0x4, 1), Some(0x4));
        assert_eq!(positions_named(0x3, 2), Some(0x3));
        // Bits that are not one for each channel are not this rule's business
        // (whoever reads the layout checks that).
        assert_eq!(positions_named(0x7, 4), Some(0x7));
        assert_eq!(positions_named(0xF, 3), Some(0xF));
    }

    /// Opus frames come out in the order of the channels' position bits, whatever
    /// the number of channels: checked against the order Opus stores them in, written
    /// here as those bits.
    #[test]
    fn opus_channels_are_put_into_the_order_of_their_position_bits() {
        // Symphonia's bits: front left, front right, front centre, LFE, rear left,
        // rear right, rear centre, side left, side right.
        let (fl, fr, fc, lfe, rl, rr, rc, sl, sr) = (0u8, 1, 2, 3, 4, 5, 8, 9, 10);
        // RFC 7845, 5.1.1.2 (one channel is "mono", here the first bit).
        let stored: [&[u8]; 8] = [
            &[fl],
            &[fl, fr],
            &[fl, fc, fr],
            &[fl, fr, rl, rr],
            &[fl, fc, fr, rl, rr],
            &[fl, fc, fr, rl, rr, lfe],
            &[fl, fc, fr, sl, sr, rc, lfe],
            &[fl, fc, fr, sl, sr, rl, rr, lfe],
        ];
        // Three frames, each sample telling its frame and its channel's bit.
        let frames = |bits: &[u8]| -> Vec<f32> {
            (0u8..3)
                .flat_map(|frame| bits.iter().map(move |bit| f32::from(frame * 100 + bit)))
                .collect()
        };
        for bits in stored {
            let channels = bits.len();
            let mut samples = frames(bits);
            if let Some(from) = opus_channel_order(channels) {
                assert_eq!(from.len(), channels);
                reorder_channels(&mut samples, from);
            }
            let mut standard = bits.to_vec();
            standard.sort_unstable();
            assert_eq!(samples, frames(&standard), "{channels} channels");
        }
        // No order is known for more.
        assert_eq!(opus_channel_order(9), None);
        assert_eq!(opus_channel_order(0), None);
    }

    #[test]
    fn non_finite_samples_become_silence() {
        let mut samples = [0.25, f32::NAN, -0.5, f32::INFINITY, f32::NEG_INFINITY, 1.0];
        sanitize(&mut samples);
        assert_eq!(samples, [0.25, 0.0, -0.5, 0.0, 0.0, 1.0]);
        // Far outside the range but still a number: brought down, sign kept. A float
        // file's few dB of headroom are left alone.
        let mut wild = [3.0e38, -3.0e38, 2.5, -63.9, 64.0];
        sanitize(&mut wild);
        assert_eq!(wild, [64.0, -64.0, 2.5, -63.9, 64.0]);
    }
}

/// Tags of a container read through Symphonia: for files the tag library does not know
/// (Matroska, WebM). Text values only, as they are written.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct MediaTags {
    pub title: String,
    pub artist: String,
    pub album_artist: String,
    pub album: String,
    pub genre: String,
    pub composers: Vec<String>,
    pub conductors: Vec<String>,
    pub date: String,
    pub track_no: Option<u32>,
    pub disc_no: Option<u32>,
    pub compilation: bool,
    /// Track gain, track peak, album gain, album peak, as written.
    pub replaygain: [Option<String>; 4],
    pub picture: Option<Vec<u8>>,
}

/// Reads the tags of `path` with Symphonia (the newest revision, the file's own and its
/// audio track's). Nothing for a file it cannot open.
pub(crate) fn read_media_tags(path: &Path) -> MediaTags {
    use symphonia::core::meta::{StandardTag, StandardVisualKey, Tag};
    let mut tags = MediaTags::default();
    let Ok(file) = std::fs::File::open(path) else {
        return tags;
    };
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let Ok(mut format) = symphonia::default::get_probe().probe(
        &hint,
        mss,
        FormatOptions::default(),
        MetadataOptions::default(),
    ) else {
        return tags;
    };
    let mut metadata = format.metadata();
    let Some(revision) = metadata.skip_to_latest() else {
        return tags;
    };
    let mut all: Vec<&Tag> = revision.media.tags.iter().collect();
    let mut visuals: Vec<_> = revision.media.visuals.iter().collect();
    for track in &revision.per_track {
        all.extend(&track.metadata.tags);
        visuals.extend(&track.metadata.visuals);
    }
    let set = |slot: &mut String, value: &str| {
        if slot.is_empty() {
            *slot = value.to_string();
        }
    };
    for tag in all {
        // Matroska names its tags by level: "ALBUM@ARTIST", "TRACK@TITLE"; the album
        // level's title is the album and its artist the album artist.
        let (level, name) = match tag.raw.key.split_once('@') {
            Some((level, name)) => (level.to_ascii_uppercase(), name.to_ascii_uppercase()),
            None => (String::new(), tag.raw.key.to_ascii_uppercase()),
        };
        let album_level = level == "ALBUM";
        let text = tag.raw.value.to_string();
        match (&tag.std, name.as_str()) {
            (_, "TITLE") if album_level => set(&mut tags.album, &text),
            (_, "ARTIST") if album_level => set(&mut tags.album_artist, &text),
            (Some(StandardTag::TrackTitle(v)), _) => set(&mut tags.title, v),
            (_, "TITLE") => set(&mut tags.title, &text),
            (Some(StandardTag::Artist(v)), _) => set(&mut tags.artist, v),
            (_, "ARTIST") => set(&mut tags.artist, &text),
            (Some(StandardTag::AlbumArtist(v)), _) => set(&mut tags.album_artist, v),
            (Some(StandardTag::Album(v)), _) => set(&mut tags.album, v),
            (_, "ALBUM") => set(&mut tags.album, &text),
            (Some(StandardTag::Genre(v)), _) => set(&mut tags.genre, v),
            (_, "GENRE") => set(&mut tags.genre, &text),
            (Some(StandardTag::Composer(v)), _) => tags.composers.push(v.to_string()),
            (_, "COMPOSER") => tags.composers.push(text),
            (Some(StandardTag::Conductor(v)), _) => tags.conductors.push(v.to_string()),
            (_, "CONDUCTOR") => tags.conductors.push(text),
            (Some(StandardTag::RecordingDate(v) | StandardTag::ReleaseDate(v)), _) => {
                set(&mut tags.date, v)
            }
            (_, "DATE_RECORDED" | "DATE_RELEASED" | "DATE") => set(&mut tags.date, &text),
            (Some(StandardTag::TrackNumber(n)), _) => {
                tags.track_no = tags.track_no.or(u32::try_from(*n).ok())
            }
            (_, "PART_NUMBER") if !album_level => {
                tags.track_no = tags.track_no.or(text.trim().parse().ok())
            }
            (Some(StandardTag::DiscNumber(n)), _) => {
                tags.disc_no = tags.disc_no.or(u32::try_from(*n).ok())
            }
            (Some(StandardTag::CompilationFlag(on)), _) => tags.compilation |= *on,
            (Some(StandardTag::ReplayGainTrackGain(v)), _) => {
                tags.replaygain[0].get_or_insert_with(|| v.to_string());
            }
            (Some(StandardTag::ReplayGainTrackPeak(v)), _) => {
                tags.replaygain[1].get_or_insert_with(|| v.to_string());
            }
            (Some(StandardTag::ReplayGainAlbumGain(v)), _) => {
                tags.replaygain[2].get_or_insert_with(|| v.to_string());
            }
            (Some(StandardTag::ReplayGainAlbumPeak(v)), _) => {
                tags.replaygain[3].get_or_insert_with(|| v.to_string());
            }
            _ => {}
        }
    }
    // A file tagged at the album level only: its artist is the album's.
    if tags.artist.is_empty() {
        tags.artist = tags.album_artist.clone();
    }
    // The front cover if one is marked as such, else the first picture.
    tags.picture = visuals
        .iter()
        .find(|v| v.usage == Some(StandardVisualKey::FrontCover))
        .or(visuals.first())
        .map(|v| v.data.to_vec());
    tags
}
