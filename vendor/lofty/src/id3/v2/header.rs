use crate::error::FakeTagError;
use crate::id3::v2::error::{Id3v2HeaderError, Id3v2ParseError};
use crate::id3::v2::restrictions::TagRestrictions;
use crate::id3::v2::util::synchsafe::SynchsafeInteger;

use std::fmt::Display;
use std::io::Read;

use byteorder::{BigEndian, ByteOrder, ReadBytesExt};

/// The ID3v2 version
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Id3v2Version {
	/// ID3v2.2
	V2,
	/// ID3v2.3
	V3,
	/// ID3v2.4
	V4,
}

impl Display for Id3v2Version {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Id3v2Version::V2 => write!(f, "ID3v2.2"),
			Id3v2Version::V3 => write!(f, "ID3v2.3"),
			Id3v2Version::V4 => write!(f, "ID3v2.4"),
		}
	}
}

/// Flags that apply to the entire tag
#[derive(Default, Copy, Clone, Debug, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct Id3v2TagFlags {
	/// Whether or not all frames are unsynchronised. See [`FrameFlags::unsynchronisation`](crate::id3::v2::FrameFlags::unsynchronisation)
	pub unsynchronisation: bool,
	/// Indicates if the tag is in an experimental stage
	pub experimental: bool,
	/// Indicates that the tag includes a footer
	///
	/// A footer will be created if the tag is written
	pub footer: bool,
	/// Whether or not to include a CRC-32 in the extended header
	///
	/// This is calculated if the tag is written
	pub crc: bool,
	/// Restrictions on the tag, written in the extended header
	///
	/// In addition to being setting this flag, all restrictions must be provided. See [`TagRestrictions`]
	pub restrictions: Option<TagRestrictions>,
}

impl Id3v2TagFlags {
	/// Get the **ID3v2.4** byte representation of the flags
	///
	/// NOTE: This does not include the extended header flags
	pub fn as_id3v24_byte(&self) -> u8 {
		let mut byte = 0;

		if self.unsynchronisation {
			byte |= 0x80;
		}

		if self.experimental {
			byte |= 0x20;
		}

		if self.footer {
			byte |= 0x10;
		}

		byte
	}

	/// Get the **ID3v2.3** byte representation of the flags
	///
	/// NOTE: This does not include the extended header flags
	pub fn as_id3v23_byte(&self) -> u8 {
		let mut byte = 0;

		if self.experimental {
			byte |= 0x40;
		}

		if self.footer {
			byte |= 0x10;
		}

		byte
	}
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct Id3v2Header {
	pub version: Id3v2Version,
	pub flags: Id3v2TagFlags,
	/// The size of the tag contents (**DOES NOT INCLUDE THE HEADER/FOOTER**)
	pub size: u32,
	pub extended_size: u32,
}

impl Id3v2Header {
	pub(crate) fn parse<R>(bytes: &mut R) -> Result<Self, Id3v2ParseError>
	where
		R: Read,
	{
		log::debug!("Parsing ID3v2 header");

		let mut header = [0; 10];
		bytes.read_exact(&mut header)?;

		if &header[..3] != b"ID3" {
			return Err(FakeTagError.into());
		}

		// Version is stored as [major, minor], but here we don't care about minor revisions unless there's an error.
		let version = match header[3] {
			2 => Id3v2Version::V2,
			3 => Id3v2Version::V3,
			4 => Id3v2Version::V4,
			major => {
				return Err(Id3v2HeaderError::BadId3v2Version(major, header[4]).into());
			},
		};

		let flags = header[5];

		// Compression was a flag only used in ID3v2.2 (bit 2).
		// At the time the ID3v2.2 specification was written, a compression scheme wasn't decided.
		// The spec recommends just ignoring the tag in this case.
		if version == Id3v2Version::V2 && flags & 0x40 == 0x40 {
			return Err(Id3v2HeaderError::V2Compression.into());
		}

		let mut flags_parsed = Id3v2TagFlags {
			unsynchronisation: flags & 0x80 == 0x80,
			experimental: (version == Id3v2Version::V4 || version == Id3v2Version::V3)
				&& flags & 0x20 == 0x20,
			footer: (version == Id3v2Version::V4 || version == Id3v2Version::V3)
				&& flags & 0x10 == 0x10,
			crc: false,         // Retrieved later if applicable
			restrictions: None, // Retrieved later if applicable
		};

		let size = BigEndian::read_u32(&header[6..]).unsynch();
		let mut extended_size = 0;

		let extended_header =
			(version == Id3v2Version::V4 || version == Id3v2Version::V3) && flags & 0x40 == 0x40;

		if extended_header {
			// OnEum: upstream reads the ID3v2.3 header by the rules of ID3v2.4, and not to its
			// end: the frames behind it were not found.
			extended_size = read_extended_header(bytes, version, &mut flags_parsed, size)?;
		}

		if extended_size > 0 && extended_size >= size {
			return Err(Id3v2HeaderError::BadExtendedHeaderSize.into());
		}

		Ok(Id3v2Header {
			version,
			flags: flags_parsed,
			size,
			extended_size,
		})
	}

	/// The total size of the tag, including the header, footer, and extended header
	pub(crate) fn full_tag_size(&self) -> u32 {
		self.size + 10 + self.extended_size + if self.flags.footer { 10 } else { 0 }
	}
}

/// Reads the whole extended header, and returns the size it has in the file.
fn read_extended_header<R: Read>(
	reader: &mut R,
	version: Id3v2Version,
	flags: &mut Id3v2TagFlags,
	tag_size: u32,
) -> Result<u32, Id3v2ParseError> {
	// In ID3v2.3, the extended header is considered separate from the frame header, and
	// thus subject to unsynchronization. In ID3v2.4, they seem to be considered one big
	// header (?) so no flags apply to it.
	//
	// It is read byte by byte, as an `UnsynchronizedStream` reads ahead of what it is asked for.
	let unsynchronized = flags.unsynchronisation && version == Id3v2Version::V3;
	let mut size_in_file = 0u32;
	let mut after_ff = false;
	let mut next = || -> Result<u8, Id3v2ParseError> {
		loop {
			let byte = reader.read_u8()?;
			size_in_file += 1;
			if unsynchronized && core::mem::replace(&mut after_ff, byte == 0xFF) && byte == 0 {
				continue;
			}
			return Ok(byte);
		}
	};

	let size = u32::from_be_bytes([next()?, next()?, next()?, next()?]);
	// How much follows: in ID3v2.4 the size is synchsafe and counts itself.
	let remaining = match version {
		Id3v2Version::V4 => size.unsynch().checked_sub(4),
		_ => Some(size),
	};
	let content = match remaining {
		Some(remaining) if remaining >= 2 && remaining < tag_size => {
			let mut content = Vec::new();
			for _ in 0..remaining {
				content.push(next()?);
			}
			content
		},
		_ => return Err(Id3v2HeaderError::BadExtendedHeaderSize.into()),
	};

	if version == Id3v2Version::V3 {
		// Two bytes of flags, the size of the padding, and the CRC
		flags.crc = content[0] & 0x80 == 0x80;
		return Ok(size_in_file);
	}

	// The number of flag bytes (always 1), the flags, and for each flag that is set the
	// length of its data and the data
	let extended_flags = content[1];
	let mut data = content.iter().copied().skip(2);
	let mut data_of = |flag: u8| {
		if extended_flags & flag == 0 {
			return None;
		}
		let length = data.next().unwrap_or(0);
		Some(data.by_ref().take(usize::from(length)).collect::<Vec<u8>>())
	};

	// The only flags we care about here are the CRC and restrictions
	let _is_an_update = data_of(0x40);
	flags.crc = data_of(0x20).is_some();
	flags.restrictions = data_of(0x10)
		.and_then(|data| data.first().copied())
		.map(TagRestrictions::from_byte);

	Ok(size_in_file)
}
