//! Opening TIFFs so that chunks have all bands.
//!
//! For RGB and CMYK with additional bands, the `tiff` crate returns only the first ones. The
//! others can have the alpha, e.g. red, green, blue, near infrared and alpha. It also undoes the
//! predictor with the wrong number of bands then, so the colors are wrong. Both don't happen for
//! gray, where it returns all bands. So let it read `PhotometricInterpretation` as gray. This
//! matters only for the color type; the samples are not changed.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use tiff::decoder::Decoder;
use tiff::tags::{ByteOrder, PhotometricInterpretation, Tag, Type};
use tiff::{ColorType, TiffResult};

/// A reader that can replace two bytes of a file.
pub(super) struct TiffReader {
    file: BufReader<File>,
    /// Position and the new bytes.
    replacement: Option<(u64, [u8; 2])>,
}

impl Read for TiffReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let Some((position, bytes)) = self.replacement else {
            return self.file.read(buf);
        };
        let start = self.file.stream_position()?;
        let len = self.file.read(buf)?;
        for (position, byte) in (position..).zip(bytes) {
            if (start..start + len as u64).contains(&position) {
                buf[(position - start) as usize] = byte;
            }
        }
        Ok(len)
    }
}

impl Seek for TiffReader {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.file.seek(pos)
    }
}

pub(super) type TiffDecoder = Decoder<TiffReader>;

/// Open a file for reading chunks with all bands. The color type of RGB and CMYK with additional
/// bands is [`ColorType::Multiband`].
pub(super) fn open_decoder(path: &Path) -> TiffResult<TiffDecoder> {
    let open = |replacement| -> TiffResult<TiffDecoder> {
        let file = BufReader::new(File::open(path)?);
        let mut decoder = Decoder::new(TiffReader { file, replacement })?;
        // The tags are parsed now.
        decoder.inner().replacement = None;
        Ok(decoder)
    };

    let mut decoder = open(None)?;
    if has_dropped_bands(&mut decoder)?
        && let Some(position) = photometric_interpretation_position(&mut decoder)?
    {
        let gray = PhotometricInterpretation::BlackIsZero.to_u16();
        let gray = match decoder.byte_order() {
            ByteOrder::LittleEndian => gray.to_le_bytes(),
            ByteOrder::BigEndian => gray.to_be_bytes(),
        };
        return open(Some((position, gray)));
    }
    Ok(decoder)
}

fn has_dropped_bands(decoder: &mut TiffDecoder) -> TiffResult<bool> {
    let band_count: u16 = decoder
        .find_tag_unsigned(Tag::SamplesPerPixel)?
        .unwrap_or(1);
    Ok(match decoder.colortype() {
        Ok(
            color @ (ColorType::RGB(_)
            | ColorType::RGBA(_)
            | ColorType::CMYK(_)
            | ColorType::CMYKA(_)),
        ) => color.num_samples() < band_count,
        _ => false,
    })
}

/// Where the value of the tag is in the file.
fn photometric_interpretation_position(decoder: &mut TiffDecoder) -> TiffResult<Option<u64>> {
    let Some(ifd) = decoder.ifd_pointer() else {
        return Ok(None);
    };
    decoder.goto_offset_u64(2)?;
    let is_bigtiff = decoder.read_short()? == 43;
    decoder.goto_offset_u64(ifd.0)?;
    let (count, first_entry, entry_len, value_offset) = if is_bigtiff {
        (decoder.read_long8()?, ifd.0 + 8, 20, 12)
    } else {
        (decoder.read_short()?.into(), ifd.0 + 2, 12, 8)
    };
    for entry in (0..count).map(|i| first_entry + i * entry_len) {
        decoder.goto_offset_u64(entry)?;
        let tag = decoder.read_short()?;
        let value_type = decoder.read_short()?;
        if tag == Tag::PhotometricInterpretation.to_u16() && value_type == Type::SHORT.to_u16() {
            return Ok(Some(entry + value_offset));
        }
    }
    Ok(None)
}
