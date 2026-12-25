# lofty 0.25.5, with a few changes

This is the source of the `lofty` crate, version 0.25.5, exactly as published on
crates.io (license: MIT OR Apache-2.0, see `Cargo.toml`), with the changes below. Each is
marked in the source with a comment that begins with "OnEum:".

To build without unpacking compressed frames:

- `src/id3/v2/frame/read.rs`, `handle_compression` (the variant compiled without the
  `id3v2_compression_support` feature): it built its error from a type and an enum
  variant that no longer exist, so upstream 0.25.5 does not compile without that
  feature. It now returns the same error through `FrameParseError::message`.

To read tags as other programs really wrote them (outside `ParsingMode::Strict`; tested in
`src/library/odd_tags.rs`):

- `src/id3/v2/frame/read.rs`: the content of a frame that cannot be read is passed over,
  where upstream gives up the whole tag, and the next frame is looked for where the size
  of this one says.
- `src/id3/v2/frame/content.rs`: a date that is no timestamp ("21/04/2017") stays as the
  text it is.
- `src/id3/v2/header.rs`: the extended header of ID3v2.3 is read by its own rules, and
  that of ID3v2.4 to its end.
- `src/id3/v2/read.rs`: ID3v2.4 tags whose frame sizes are plain numbers (iTunes) are
  read; a whole date in `TYER` is not lost.
- `src/id3/v2/tag.rs`: a track or disc number that is more than a number ("12 of 20") is
  given as it is written.
- `src/util/text.rs`: UTF-16 without a byte order mark or with a byte too many is read.
  Text that ought to be UTF-8 and is not is given byte for byte, also in
  `src/ogg/tag/read.rs`, `src/ape/tag/read.rs` and `src/iff/wav/tag/read.rs`; the
  application reads old Korean text from it (`library::legacy`).

Why it is here: OnEum builds lofty **without** `id3v2_compression_support`. With it, a
compressed ID3v2 frame is unpacked without any limit, so a file of a few kilobytes can
ask for gigabytes of memory while the library is scanned (see docs/TESTING.md,
"보안 점검"). Without it such a frame is refused.

`Cargo.toml` of OnEum points here with `[patch.crates-io]`. When a lofty release builds
without the feature (or limits what it unpacks) and passes the tests of
`src/library/odd_tags.rs`, delete this folder and the patch entry.
