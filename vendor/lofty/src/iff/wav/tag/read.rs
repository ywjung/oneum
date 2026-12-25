use super::RiffInfoList;
use crate::config::ParsingMode;
use crate::iff::chunk::{Chunks, valid_fourcc};
use crate::iff::wav::tag::error::RiffInfoListParseError;
use crate::util::text::{utf8_decode_str, utf8_or_latin1_decode};

use std::io::{Read, Seek};

use byteorder::LittleEndian;

pub(in crate::iff::wav) fn parse_riff_info<R>(
	chunks: &mut Chunks<&mut R, LittleEndian>,
	tag: &mut RiffInfoList,
	parse_mode: ParsingMode,
) -> Result<(), RiffInfoListParseError>
where
	R: Read + Seek,
{
	while let Some(mut chunk) = chunks.next(parse_mode)? {
		let key_str = utf8_decode_str(&chunk.fourcc)?;

		if !valid_fourcc(chunk.fourcc) {
			return Err(RiffInfoListParseError::invalid_fourcc(chunk.fourcc));
		}

		let key = key_str.to_owned();
		// RIFF INFO tags have no standard text encoding, so they will occasionally default
		// to the system encoding, which isn't always UTF-8.
		// OnEum: such a value is given byte for byte, where upstream leaves it out.
		let value = if parse_mode == ParsingMode::Strict {
			chunk.read_string(None)?
		} else {
			utf8_or_latin1_decode(chunk.content()?)
		};

		tag.items.push((key, value));
	}

	Ok(())
}
