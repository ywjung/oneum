//! Demuxing and decoding of one audio file: with Symphonia, for DSD with
//! [`super::dsd`], for WavPack and Monkey's Audio with [`super::blocks`].
use super::blocks::{self, Blocks};
use super::dsd::DsdDecoder;
use super::mp4_edit::{self, Trim};
use super::source::FileInMemory;
use super::{PlaybackError, PlaybackErrorKind};
use std::path::Path;
use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::{Time, TimeBase};

/// The codecs a file's audio may be in: those of the decoding library, and Opus from a
/// crate of its own (the library reads Opus out of Ogg, Matroska and MP4 files but
/// does not decode it).
fn codecs() -> &'static symphonia::core::codecs::registry::CodecRegistry {
    use symphonia::core::codecs::registry::CodecRegistry;
    static CODECS: std::sync::LazyLock<CodecRegistry> = std::sync::LazyLock::new(|| {
        let mut codecs = CodecRegistry::new();
        symphonia::default::register_enabled_codecs(&mut codecs);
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
                    // The end of the file (some readers tell it as an error).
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
    /// For AAC in an MP4 file: which frames of the decoded stream are the music (the
    /// reader does not act on the file's edit list or Apple's gapless note itself).
    trim: Option<Trim>,
    /// For Opus with channels that are not decoded in the standard order: where in a
    /// decoded frame each channel of the standard order is (see [`opus_channel_order`]).
    reorder: Option<&'static [usize]>,
    /// After a seek: source frame the output must start at. Decoded audio before it is
    /// dropped using packet timestamps. `Some(u64::MAX)` means "at end of stream".
    drop_until: Option<u64>,
    consecutive_errors: u32,
    /// Corrupt packets skipped so far (reported for diagnostics).
    skipped_packets: u32,
    /// Where (in source frames, from the packet timestamps) the audio `next` gave last
    /// starts. Unlike a count of what was given, this stays right when a damaged packet
    /// is skipped.
    position: u64,
    /// Bytes read since the last packet that decoded (see [`Watched`]).
    since_audio: std::sync::Arc<std::sync::atomic::AtomicU64>,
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
/// stereo plays, HE-AAC and 5.1 AAC do not. `Err` says why not.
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

/// A source that stops giving bytes once [`MAX_BYTES_WITHOUT_AUDIO`] have been read
/// since the counter was last reset (by a packet that decoded).
struct Watched {
    inner: Box<dyn MediaSource>,
    since_audio: std::sync::Arc<std::sync::atomic::AtomicU64>,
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
            return self.inner.read(buf);
        }
        if read >= MAX_BYTES_WITHOUT_AUDIO {
            return Err(no_audio_error());
        }
        let n = self.inner.read(buf)?;
        self.since_audio.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

impl std::io::Seek for Watched {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(to)
    }
}

impl MediaSource for Watched {
    fn is_seekable(&self) -> bool {
        self.inner.is_seekable()
    }

    fn byte_len(&self) -> Option<u64> {
        self.inner.byte_len()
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
fn after_leading_tags(mut source: Box<dyn MediaSource>) -> Box<dyn MediaSource> {
    use std::io::{Read, Seek, SeekFrom};
    let mut start = 0u64;
    for _ in 0..MAX_LEADING_TAGS {
        let mut header = [0u8; 10];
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
    if start == 0 {
        return source;
    }
    Box::new(FromOffset {
        inner: source,
        start,
    })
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
        let since_audio = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let watched = Watched {
            inner: after_leading_tags(source),
            since_audio: std::sync::Arc::clone(&since_audio),
        };
        let mss = MediaSourceStream::new(Box::new(watched), Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let format = symphonia::default::get_probe()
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
        let total_frames = track.num_frames;
        let stated_delay = track.delay;
        let has_gapless_info = track.delay.is_some() || track.padding.is_some();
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
        // A container that knows only its own length (Matroska): the frames from that.
        let total_frames = total_frames.or_else(|| {
            let media = format.media_info();
            let (base, length) = (media.time_base?, media.duration?);
            let frames =
                i128::from(length.get()) * i128::from(base.numer.get()) * i128::from(sample_rate)
                    / i128::from(base.denom.get());
            u64::try_from(frames).ok().filter(|f| *f > 0)
        });
        let codec = decoder.codec_info().short_name.to_string();
        let reorder = (codec == "opus")
            .then(|| opus_channel_order(channels))
            .flatten();
        // AAC's priming and padding: the reader passes them on as audio. What the file
        // says about them is read here and applied while decoding.
        let trim = (codec == "aac" && !has_gapless_info)
            .then(|| again.or_else(|| second_look(path)))
            .flatten()
            .and_then(|file| mp4_edit::read(std::io::BufReader::new(file), sample_rate))
            // A note that claims more music than the track holds is wrong about the
            // length shown and sought in: the track's own length (less the priming) wins.
            .map(
                |trim| match total_frames.map(|n| n.saturating_sub(trim.delay)) {
                    Some(held) if held > 0 && trim.valid > held => Trim {
                        valid: held,
                        ..trim
                    },
                    _ => trim,
                },
            );
        // Opus in an Ogg file: the reader names the frames in front of the music (the
        // pre-skip) and counts them in the track's length, and the decoder gives them
        // as audio like the rest; so does it the frames after the music in the last
        // packet. (Matroska's reader names neither: there a few milliseconds stay at
        // both ends.)
        let trim = trim.or_else(|| {
            let delay = u64::from(stated_delay.filter(|_| codec == "opus")?);
            let valid = total_frames?.checked_sub(delay).filter(|n| *n > 0)?;
            Some(Trim { delay, valid })
        });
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
            trim,
            reorder,
            drop_until: None,
            consecutive_errors: 0,
            skipped_packets: 0,
            position: 0,
            since_audio,
        })
    }

    /// Converts a track timestamp to a source frame index.
    fn ts_to_frame(&self, ts: i64) -> i64 {
        match self.time_base {
            Some(tb) => {
                let num =
                    i128::from(ts) * i128::from(tb.numer.get()) * i128::from(self.info.sample_rate);
                (num / i128::from(tb.denom.get())) as i64
            }
            None => ts,
        }
    }

    /// Seeks so that the next decoded frame is `frame` (in source frames). Seeking past the
    /// end leaves the decoder at end of stream.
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
        // Positions are counted in the music; the decoded stream has the priming in front.
        let frame = frame.saturating_add(self.trim.map_or(0, |t| t.delay));
        let preroll = u64::from(self.info.sample_rate) / 8;
        let secs = frame.saturating_sub(preroll) as f64 / f64::from(self.info.sample_rate);
        let Some(time) = Time::try_from_secs_f64(secs) else {
            return Err(err(
                PlaybackErrorKind::Corrupt,
                "seek position out of range",
            ));
        };
        match self.format.seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time,
                track_id: Some(self.track_id),
            },
        ) {
            Ok(_) => {
                self.decoder.reset();
                self.drop_until = Some(frame);
                Ok(())
            }
            // Out of range or unseekable, or past the last audio there is (the end
            // of the file, the damage after it): played from the end, the track
            // finishes, as a read there would.
            Err(SymError::SeekError(_)) => {
                self.drop_until = Some(u64::MAX);
                Ok(())
            }
            Err(SymError::IoError(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::InvalidData
                ) =>
            {
                self.drop_until = Some(u64::MAX);
                Ok(())
            }
            // The place cannot be read (a server that does not answer, a drive that
            // went away): the track could not be read, not one that has ended.
            Err(SymError::IoError(e)) => Err(err(
                PlaybackErrorKind::FileUnreadable,
                format!("seek failed: {}", e.kind()),
            )),
            Err(other) => Err(err(PlaybackErrorKind::Corrupt, other.to_string())),
        }
    }

    /// Decodes the next packet into `out` (cleared first) as interleaved f32 at the source
    /// channel count. Returns `Ok(false)` at end of stream. Damaged packets are skipped.
    fn next(&mut self, out: &mut Vec<f32>) -> Result<bool, PlaybackError> {
        out.clear();
        loop {
            if self.drop_until == Some(u64::MAX) {
                return Ok(false);
            }
            let packet = match self.format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => return Ok(false),
                Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Ok(false);
                }
                // Far past the last audio there is only damage: the track ends there.
                Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::InvalidData => {
                    tracing::debug!("{e}: ending the track");
                    return Ok(false);
                }
                Err(SymError::ResetRequired) => return Ok(false),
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
                    // trimmed of the encoder delay itself included).
                    let trimmed = i64::try_from(packet.trim_start.get()).unwrap_or(0);
                    let mut start = self.ts_to_frame(packet.pts.get().saturating_add(trimmed));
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
                    if let Some(target) = self.drop_until {
                        let target = i64::try_from(target).unwrap_or(i64::MAX);
                        let left = (out.len() / channels) as i64;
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
                    // In the music's frames (the stream has the priming in front).
                    let delay = self.trim.map_or(0, |t| i64::try_from(t.delay).unwrap_or(0));
                    self.position = u64::try_from(start.saturating_sub(delay)).unwrap_or(0);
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
    use super::{opus_channel_order, positions_named, reorder_channels, sanitize};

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
