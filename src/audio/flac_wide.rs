//! FLAC of two channels in 32 bits, which the `flac` program writes since version 1.4.
//!
//! The library that decodes FLAC holds every sample in 32 bits. Two channels are mostly
//! stored as one of them (or their mean) and the difference between them, and the
//! difference of two 32-bit samples has 33 bits: of such a file the library makes noise.
//! The decoder here counts in 64 bits. It is used for these files alone; every other
//! FLAC stays with the library's, which is the faster one.
use md5::{Digest as _, Md5};
use symphonia::core::audio::{
    AsGenericAudioBufferRef as _, AudioBuffer, AudioMut as _, AudioSpec, GenericAudioBufferRef,
};
use symphonia::core::codecs::CodecInfo;
use symphonia::core::codecs::audio::{
    AudioCodecParameters, AudioDecoder, AudioDecoderOptions, FinalizeResult, VerificationCheck,
};
use symphonia::core::codecs::registry::{RegisterableAudioDecoder, SupportedAudioCodec};
use symphonia::core::errors::{Result, decode_error};
use symphonia::core::io::{BitReaderLtr, ReadBitsLtr as _};
use symphonia::core::packet::PacketRef;
use symphonia::default::codecs::FlacDecoder;

/// The bits of a sample in the files this decoder is for.
const BITS: u32 = 32;

pub struct WideFlac {
    params: AudioCodecParameters,
    buf: AudioBuffer<i32>,
    /// The two stored channels of a frame, before they are made left and right.
    stored: [Vec<i64>; 2],
    /// The checksum of what was decoded, where the file is to be verified.
    sum: Option<Md5>,
}

impl RegisterableAudioDecoder for WideFlac {
    /// The decoder for a FLAC stream: this one or the library's.
    fn try_registry_new(
        params: &AudioCodecParameters,
        options: &AudioDecoderOptions,
    ) -> Result<Box<dyn AudioDecoder>> {
        let usual = FlacDecoder::try_new(params, options)?;
        let params = usual.codec_params().clone();
        let (Some(rate), Some(channels)) = (params.sample_rate, params.channels.clone()) else {
            return Ok(Box::new(usual));
        };
        if params.bits_per_sample != Some(BITS) || channels.count() != 2 {
            return Ok(Box::new(usual));
        }
        Ok(Box::new(Self {
            params,
            buf: AudioBuffer::new(AudioSpec::new(rate, channels), 0),
            stored: [Vec::new(), Vec::new()],
            sum: options.verify.then(Md5::new),
        }))
    }

    fn supported_codecs() -> &'static [SupportedAudioCodec] {
        FlacDecoder::supported_codecs()
    }
}

impl AudioDecoder for WideFlac {
    fn codec_info(&self) -> &CodecInfo {
        &Self::supported_codecs()[0].info
    }

    fn codec_params(&self) -> &AudioCodecParameters {
        &self.params
    }

    /// (A frame is decoded by itself: nothing is kept from the one before.)
    fn reset(&mut self) {}

    fn decode_ref(&mut self, packet: &PacketRef<'_>) -> Result<GenericAudioBufferRef<'_>> {
        self.buf.clear();
        self.decode_frame(packet.data)?;
        Ok(self.buf.as_generic_audio_buffer_ref())
    }

    fn finalize(&mut self) -> FinalizeResult {
        let mut result = FinalizeResult::default();
        if let (Some(sum), Some(VerificationCheck::Md5(stated))) =
            (&self.sum, &self.params.verification_check)
        {
            result.verify_ok = Some(sum.clone().finalize()[..] == stated[..]);
        }
        result
    }

    fn last_decoded(&self) -> GenericAudioBufferRef<'_> {
        self.buf.as_generic_audio_buffer_ref()
    }
}

impl WideFlac {
    /// Decodes one frame into the buffer.
    fn decode_frame(&mut self, frame: &[u8]) -> Result<()> {
        let head = FrameHead::read(frame)?;
        let mut bits = BitReaderLtr::new(&frame[head.length..]);
        let [one, two] = &mut self.stored;
        for (channel, extra) in [&mut *one, &mut *two]
            .into_iter()
            .zip(head.kind.extra_bits())
        {
            channel.clear();
            channel.resize(head.samples, 0);
            read_channel(&mut bits, BITS + extra, channel)?;
        }
        for (one, two) in one.iter_mut().zip(two) {
            (*one, *two) = head.kind.left_right(*one, *two);
        }
        if self.buf.capacity() < head.samples {
            self.buf.grow_capacity(head.samples);
        }
        self.buf.render_uninit(Some(head.samples));
        for (channel, stored) in self.stored.iter().enumerate() {
            let Some(plane) = self.buf.plane_mut(channel) else {
                return decode_error("flac: a channel is missing");
            };
            for (out, sample) in plane.iter_mut().zip(stored) {
                *out = *sample as i32;
            }
        }
        if let Some(sum) = &mut self.sum {
            let [one, two] = &self.stored;
            for (one, two) in one.iter().zip(two) {
                sum.update((*one as i32).to_le_bytes());
                sum.update((*two as i32).to_le_bytes());
            }
        }
        Ok(())
    }
}

/// How the two channels of a frame are stored.
#[derive(Clone, Copy)]
enum Kind {
    /// Each by itself.
    LeftRight,
    /// The difference in the place of the right one.
    LeftSide,
    /// The difference in the place of the left one.
    SideRight,
    /// Their mean and the difference.
    MidSide,
}

impl Kind {
    /// How many bits more than a sample of the file the stored channels have.
    fn extra_bits(self) -> [u32; 2] {
        match self {
            Kind::LeftRight => [0, 0],
            Kind::LeftSide | Kind::MidSide => [0, 1],
            Kind::SideRight => [1, 0],
        }
    }

    fn left_right(self, one: i64, two: i64) -> (i64, i64) {
        match self {
            Kind::LeftRight => (one, two),
            Kind::LeftSide => (one, one.wrapping_sub(two)),
            Kind::SideRight => (one.wrapping_add(two), two),
            Kind::MidSide => {
                // (The mean is rounded down; the last bit of the difference tells what
                // was lost.)
                let sum = one.wrapping_shl(1) | (two & 1);
                (sum.wrapping_add(two) >> 1, sum.wrapping_sub(two) >> 1)
            }
        }
    }
}

/// What stands in front of the channels of a frame.
struct FrameHead {
    /// Its length in bytes.
    length: usize,
    samples: usize,
    kind: Kind,
}

impl FrameHead {
    fn read(frame: &[u8]) -> Result<Self> {
        const SHORT: &str = "flac: a frame is cut short";
        let byte = |at: usize| frame.get(at).copied().map(usize::from);
        let (Some(0xFF), Some(0xF8 | 0xF9), Some(sizes), Some(layout), Some(number)) =
            (byte(0), byte(1), byte(2), byte(3), byte(4))
        else {
            return decode_error("flac: not a frame");
        };
        let kind = match layout >> 4 {
            1 => Kind::LeftRight,
            8 => Kind::LeftSide,
            9 => Kind::SideRight,
            10 => Kind::MidSide,
            _ => return decode_error("flac: not a frame of two channels"),
        };
        // (0: the bits the file says; 7: 32.)
        if !matches!(layout >> 1 & 7, 0 | 7) {
            return decode_error("flac: a frame of another depth than its file");
        }
        // The number of the frame, in one to seven bytes, as UTF-8 writes one.
        let mut at = 4 + ((number as u8).leading_ones() as usize).max(1);
        let samples = match sizes >> 4 {
            1 => 192,
            n @ 2..=5 => 576 << (n - 2),
            6 => {
                at += 1;
                byte(at - 1).map_or(0, |n| n + 1)
            }
            7 => {
                at += 2;
                (byte(at - 2).zip(byte(at - 1))).map_or(0, |(high, low)| (high << 8 | low) + 1)
            }
            n @ 8.. => 256 << (n - 8),
            _ => 0,
        };
        // The sample rate, where it is written out.
        at += match sizes & 15 {
            12 => 1,
            13 | 14 => 2,
            _ => 0,
        };
        let sum = (frame.get(..at)).map(|head| head.iter().fold(0, |sum, byte| crc8(sum ^ byte)));
        if sum.is_none() || sum != frame.get(at).copied() {
            return decode_error("flac: the head of a frame is damaged");
        }
        if samples == 0 {
            return decode_error(SHORT);
        }
        Ok(Self {
            length: at + 1,
            samples,
            kind,
        })
    }
}

/// One byte's step of the checksum of a frame's head.
fn crc8(byte: u8) -> u8 {
    (0..8).fold(byte, |sum, _| {
        (sum << 1) ^ if sum & 0x80 != 0 { 0x07 } else { 0 }
    })
}

/// Reads a stored channel of `width` bits.
fn read_channel(bits: &mut BitReaderLtr<'_>, width: u32, out: &mut [i64]) -> Result<()> {
    if bits.read_bool()? {
        return decode_error("flac: not a channel");
    }
    let kind = bits.read_bits_leq32(6)?;
    // Bits at the end of every sample that are zero, and left out.
    let zeros = match bits.read_bool()? {
        true => bits.read_unary_zeros()?.saturating_add(1),
        false => 0,
    };
    let Some(width) = width.checked_sub(zeros).filter(|width| *width > 0) else {
        return decode_error("flac: a channel without bits");
    };
    match kind {
        0 => {
            let same = bits.read_bits_leq64_signed(width)?;
            out.fill(same);
        }
        1 => read_plain(bits, width, out)?,
        8..=12 => {
            let order = kind as usize - 8;
            // (Each the difference of the one before, from no difference at all on.)
            let factors: &[i64] = [&[][..], &[1], &[2, -1], &[3, -3, 1], &[4, -6, 4, -1]][order];
            read_first(bits, width, order, out)?;
            read_rest(bits, order, out)?;
            predict(factors, 0, out);
        }
        32..=63 => {
            let order = kind as usize - 31;
            read_first(bits, width, order, out)?;
            let precision = bits.read_bits_leq32(4)? + 1;
            let shift = bits.read_bits_leq32(5)?;
            // (The shift is a signed number, and no encoder writes one below zero.)
            if precision > 15 || shift > 15 {
                return decode_error("flac: a prediction that is not allowed");
            }
            let mut factors = [0; 32];
            for factor in &mut factors[..order] {
                *factor = i64::from(bits.read_bits_leq32_signed(precision)?);
            }
            read_rest(bits, order, out)?;
            predict(&factors[..order], shift, out);
        }
        _ => return decode_error("flac: a channel of an unknown kind"),
    }
    if zeros > 0 {
        out.iter_mut()
            .for_each(|sample| *sample = sample.wrapping_shl(zeros));
    }
    Ok(())
}

/// Reads samples that are written as they are.
fn read_plain(bits: &mut BitReaderLtr<'_>, width: u32, out: &mut [i64]) -> Result<()> {
    for sample in out {
        *sample = bits.read_bits_leq64_signed(width)?;
    }
    Ok(())
}

/// Reads the samples a prediction begins from.
fn read_first(
    bits: &mut BitReaderLtr<'_>,
    width: u32,
    order: usize,
    out: &mut [i64],
) -> Result<()> {
    match out.get_mut(..order) {
        Some(first) => read_plain(bits, width, first),
        None => decode_error("flac: a frame shorter than its prediction"),
    }
}

/// Reads how far each sample after the first `order` is from what is predicted for it.
fn read_rest(bits: &mut BitReaderLtr<'_>, order: usize, out: &mut [i64]) -> Result<()> {
    let parameter_bits = match bits.read_bits_leq32(2)? {
        0 => 4,
        1 => 5,
        _ => return decode_error("flac: a residual of an unknown kind"),
    };
    let parts = 1usize << bits.read_bits_leq32(4)?;
    let length = out.len() / parts;
    if length * parts != out.len() || order > length {
        return decode_error("flac: a residual that does not fit its frame");
    }
    for (part, out) in out.chunks_mut(length.max(1)).enumerate() {
        let out = &mut out[if part == 0 { order } else { 0 }..];
        let parameter = bits.read_bits_leq32(parameter_bits)?;
        if parameter == (1 << parameter_bits) - 1 {
            let width = bits.read_bits_leq32(5)?;
            for sample in out {
                *sample = i64::from(bits.read_bits_leq32_signed(width)?);
            }
            continue;
        }
        for sample in out {
            let high = u64::from(bits.read_unary_zeros()?);
            let folded = high << parameter | u64::from(bits.read_bits_leq32(parameter)?);
            *sample = (folded >> 1).cast_signed() ^ -(folded & 1).cast_signed();
        }
    }
    Ok(())
}

/// Adds to each sample after the first ones what those before it predict: the sum of
/// them, each with its factor (the nearest first), shifted by `shift`.
fn predict(factors: &[i64], shift: u32, out: &mut [i64]) {
    for at in factors.len()..out.len() {
        let (before, rest) = out.split_at_mut(at);
        let sum = (before.iter().rev().zip(factors)).fold(0i64, |sum, (sample, factor)| {
            sum.wrapping_add(sample.wrapping_mul(*factor))
        });
        rest[0] = rest[0].wrapping_add(sum >> shift);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use symphonia::core::codecs::audio::well_known::CODEC_ID_FLAC;
    use symphonia::core::units::{Duration, Timestamp};

    /// Frames with any of their bits turned over are decoded or refused, and nothing is
    /// made of them but as many samples as their head says. (In a FLAC file the reader
    /// drops a frame whose checksum is wrong; in other containers nothing does.)
    #[test]
    fn damaged_frames_are_decoded_or_refused() {
        let fixture = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/tone_32bit.flac"
        );
        let file = std::fs::read(fixture).expect("fixture");
        let mut places: Vec<usize> = (42..file.len())
            .filter(|at| FrameHead::read(&file[*at..]).is_ok())
            .collect();
        assert_eq!(places.len(), 8, "frames of 512");
        places.push(file.len());
        let mut params = AudioCodecParameters::new();
        params
            .for_codec(CODEC_ID_FLAC)
            .with_extra_data(file[8..42].into());
        let options = AudioDecoderOptions::default().verify(true);
        let mut decoder = WideFlac::try_registry_new(&params, &options).expect("a decoder");
        let mut decode = |frame: &[u8]| {
            let packet = PacketRef::new(0, Timestamp::ZERO, Duration::ZERO, frame);
            decoder.decode_ref(&packet).map(|sound| sound.frames())
        };
        let mut noise = crate::testing::Noise::new(32);
        let (mut decoded, mut refused) = (0, 0);
        for round in 0..4_000 {
            let place = round % 8;
            let mut frame = file[places[place]..places[place + 1]].to_vec();
            assert_eq!(decode(&frame).expect("a good frame"), 512);
            let head = FrameHead::read(&frame).expect("a head").length;
            for _ in 0..=noise.next() % 3 {
                // (Mostly in what says how the rest is to be read.)
                let reach = if noise.next().is_multiple_of(2) {
                    head + 24
                } else {
                    frame.len()
                };
                let at = noise.next() as usize % reach;
                frame[at] ^= 1 << (noise.next() % 8);
            }
            if noise.next().is_multiple_of(4) {
                frame.truncate(noise.next() as usize % frame.len());
            }
            if let Some((sum, before)) = frame.get_mut(..head).and_then(<[u8]>::split_last_mut) {
                *sum = before.iter().fold(0, |sum, byte| crc8(sum ^ byte));
            }
            match decode(&frame) {
                Ok(samples) => {
                    let head = FrameHead::read(&frame).expect("a head");
                    assert_eq!(samples, head.samples, "round {round}");
                    decoded += 1;
                }
                Err(_) => refused += 1,
            }
        }
        assert!(decoded > 500 && refused > 500, "{decoded} and {refused}");
    }
}
