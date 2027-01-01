//! Conversion of decoded samples to 8 bits.
//!
//! 8-bit samples are used as they are. Samples of all other types are scaled linearly from one
//! [`ValueRange`] to 0-255. It has to be the same for all chunks of all sources. Otherwise, there
//! would be seams between them.
//!
//! Nodata is matched before scaling, because different values can have the same 8-bit value.
//!
//! Nodata and the range refer to the values in the file, also if it is MinIsWhite
//! ([`PhotometricInterpretation::WhiteIsZero`]). Only the 8-bit values of such files are inverted.

use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::str::FromStr;

use rayon::prelude::*;
use tiff::decoder::{Decoder, DecodingResult, DecodingSampleType};
use tiff::tags::{ExtraSamples, PhotometricInterpretation, Tag};
use tiff::{ColorType, TiffResult};

use super::cache::ChunkData;
use super::source::{SourceFile, check_ycbcr_support, ycbcr_to_rgb};
use crate::resample::{NoDataSpec, parse_nodata};

/// The values that become 0 and 255. Values outside are clamped.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ValueRange {
    min: f64,
    max: f64,
}

impl ValueRange {
    pub(super) const EMPTY: Self = Self {
        min: f64::INFINITY,
        max: f64::NEG_INFINITY,
    };

    fn union(self, other: Self) -> Self {
        Self {
            min: self.min.min(other.min),
            max: self.max.max(other.max),
        }
    }

    /// Swap black and white. Only for [`Self::scale()`].
    fn inverted(self) -> Self {
        Self {
            min: self.max,
            max: self.min,
        }
    }

    /// Everything is 0 if the range is empty or a single value.
    fn scale(self, value: f64) -> u8 {
        if self.min == self.max {
            return 0;
        }
        // NaN if the range is empty, which becomes 0
        let t = (value - self.min) / (self.max - self.min);
        let scaled = t.clamp(0.0, 1.0) * 255.0;
        // The same as `round()`, which is much slower.
        let floor = scaled as u8;
        floor + u8::from(scaled - f64::from(floor) >= 0.5)
    }
}

impl FromStr for ValueRange {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (min, max) = s.split_once(',').ok_or("expected MIN,MAX")?;
        let parse = |v: &str| v.trim().parse().map_err(|_| "expected two numbers");
        let (min, max): (f64, f64) = (parse(min)?, parse(max)?);
        if !min.is_finite() || !max.is_finite() {
            return Err("MIN and MAX must be finite");
        }
        if min >= max {
            return Err("MIN must be less than MAX");
        }
        Ok(Self { min, max })
    }
}

impl std::fmt::Display for ValueRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{},{}", self.min, self.max)
    }
}

/// How samples are converted. The same for all sources.
#[derive(Debug, Clone, Copy)]
pub(super) struct SampleConversion {
    pub(super) nodata: Option<NoDataSpec>,
    /// Not used for 8-bit sources.
    pub(super) range: ValueRange,
}

trait Sample: Copy + PartialEq {
    /// Value of an alpha band that means opaque. GDAL uses 255 for 32-bit and 64-bit types.
    /// For floats, 1 is common, too. Since larger values are clamped, both are opaque.
    const OPAQUE: f64;
    fn to_f64(self) -> f64;
    /// `None` if the type doesn't have the value. Floats are rounded to the precision of the type.
    fn from_f64(value: f64) -> Option<Self>;
    /// Swap black and white like the `tiff` crate does for MinIsWhite files.
    fn invert(self) -> Self;
}

macro_rules! impl_sample_for_integers {
    ($($t:ty: $opaque:expr),*) => {$(
        impl Sample for $t {
            const OPAQUE: f64 = $opaque as f64;
            fn to_f64(self) -> f64 {
                self as f64
            }
            fn from_f64(value: f64) -> Option<Self> {
                let converted = value as Self;
                (converted as f64 == value).then_some(converted)
            }
            fn invert(self) -> Self {
                // MAX - self for unsigned integers. Signed ones can't be MinIsWhite.
                !self
            }
        }
    )*};
}
impl_sample_for_integers!(
    u8: u8::MAX, u16: u16::MAX, u32: 255, u64: 255,
    i8: i8::MAX, i16: i16::MAX, i32: 255, i64: 255
);

impl Sample for f32 {
    const OPAQUE: f64 = 1.0;
    fn to_f64(self) -> f64 {
        self.into()
    }
    fn from_f64(value: f64) -> Option<Self> {
        let rounded = value as f32;
        (rounded.is_infinite() == value.is_infinite()).then_some(rounded)
    }
    fn invert(self) -> Self {
        1.0 - self
    }
}

impl Sample for f64 {
    const OPAQUE: f64 = 1.0;
    fn to_f64(self) -> f64 {
        self
    }
    fn from_f64(value: f64) -> Option<Self> {
        Some(value)
    }
    fn invert(self) -> Self {
        1.0 - self
    }
}

/// Evaluate `$body` with the samples of a `DecodingResult` as `$samples`.
macro_rules! with_samples {
    ($result:expr, $samples:ident => $body:expr) => {
        match $result {
            DecodingResult::U8($samples) => $body,
            DecodingResult::U16($samples) => $body,
            DecodingResult::U32($samples) => $body,
            DecodingResult::U64($samples) => $body,
            DecodingResult::I8($samples) => $body,
            DecodingResult::I16($samples) => $body,
            DecodingResult::I32($samples) => $body,
            DecodingResult::I64($samples) => $body,
            DecodingResult::F16(samples) => {
                let $samples: Vec<f32> = samples.into_iter().map(f32::from).collect();
                $body
            }
            DecodingResult::F32($samples) => $body,
            DecodingResult::F64($samples) => $body,
        }
    };
}

fn nodata_as<T: Sample>(nodata: NoDataSpec) -> Option<[T; 3]> {
    let [r, g, b] = nodata.0.map(T::from_f64);
    Some([r?, g?, b?])
}

/// The nodata value to compare with the samples of [`read_original_chunk()`].
fn nodata_for_samples<T: Sample>(
    nodata: Option<NoDataSpec>,
    photometric: PhotometricInterpretation,
) -> Option<[T; 3]> {
    let nodata = nodata_as(nodata?)?;
    Some(match photometric {
        // Round floats in the same way as the samples.
        PhotometricInterpretation::WhiteIsZero => nodata.map(|v: T| v.invert().invert()),
        _ => nodata,
    })
}

/// The nodata value as it is stored in a file of the sample type. `None` if it can't be stored.
fn nodata_for_type(nodata: NoDataSpec, sample_type: DecodingSampleType) -> Option<NoDataSpec> {
    fn stored<T: Sample>(nodata: NoDataSpec) -> Option<NoDataSpec> {
        Some(NoDataSpec(nodata_as::<T>(nodata)?.map(T::to_f64)))
    }
    match sample_type {
        DecodingSampleType::U8 => stored::<u8>(nodata),
        DecodingSampleType::U16 => stored::<u16>(nodata),
        DecodingSampleType::U32 => stored::<u32>(nodata),
        DecodingSampleType::U64 => stored::<u64>(nodata),
        DecodingSampleType::I8 => stored::<i8>(nodata),
        DecodingSampleType::I16 => stored::<i16>(nodata),
        DecodingSampleType::I32 => stored::<i32>(nodata),
        DecodingSampleType::I64 => stored::<i64>(nodata),
        DecodingSampleType::F16 | DecodingSampleType::F32 => stored::<f32>(nodata),
        DecodingSampleType::F64 => stored::<f64>(nodata),
    }
}

fn photometric_interpretation<R: Read + Seek>(
    decoder: &mut Decoder<R>,
) -> Result<PhotometricInterpretation, Box<dyn std::error::Error>> {
    let value = decoder.get_tag_unsigned(Tag::PhotometricInterpretation)?;
    PhotometricInterpretation::from_u16(value)
        .ok_or_else(|| "unknown PhotometricInterpretation".into())
}

fn invert<T: Sample>(samples: &mut [T]) {
    for v in samples {
        *v = v.invert();
    }
}

/// Decode a chunk to the samples in the file, which has the given `format`.
///
/// `Decoder::read_chunk()` inverts the samples of MinIsWhite files. This inverts them back, which
/// is exact for integers. Floats can differ slightly from the file, because they have been rounded.
pub(super) fn read_original_chunk<R: Read + Seek>(
    decoder: &mut Decoder<R>,
    chunk_idx: u32,
    format: SampleFormat,
) -> TiffResult<DecodingResult> {
    let mut chunk = decoder.read_chunk(chunk_idx)?;
    if format.photometric == PhotometricInterpretation::WhiteIsZero {
        match &mut chunk {
            DecodingResult::U8(samples) => invert(samples),
            DecodingResult::U16(samples) => invert(samples),
            DecodingResult::U32(samples) => invert(samples),
            DecodingResult::U64(samples) => invert(samples),
            DecodingResult::F32(samples) => invert(samples),
            DecodingResult::F64(samples) => invert(samples),
            // `read_chunk()` returns an error for the other types, because it can't invert them.
            _ => {}
        }
    }
    Ok(chunk)
}

/// Number of bands that are rendered as color, which are the first ones.
fn color_band_count(stride: usize) -> usize {
    if stride >= 3 { 3 } else { 1 }
}

/// RGB of a pixel. Gray is R = G = B.
pub(super) fn color<T: Copy>(px: &[T]) -> [T; 3] {
    match color_band_count(px.len()) {
        3 => [px[0], px[1], px[2]],
        _ => [px[0]; 3],
    }
}

/// The band that is rendered as alpha.
pub(super) fn alpha_band(stride: usize) -> Option<usize> {
    match stride {
        0 | 1 | 3 => None,
        2 => Some(1),
        _ => Some(3),
    }
}

/// Whether [`alpha_band()`] is really alpha. In a multi-band TIFF, it can be anything,
/// e.g. near infrared.
fn has_alpha<R: Read + Seek>(decoder: &mut Decoder<R>) -> bool {
    match decoder.colortype() {
        Ok(ColorType::RGBA(_)) => true,
        Ok(ColorType::Multiband { num_samples, .. }) => {
            let extra_samples = decoder
                .get_tag_u16_vec(Tag::ExtraSamples)
                .unwrap_or_default();
            // They describe the last bands.
            let first = usize::from(num_samples).saturating_sub(extra_samples.len());
            alpha_band(num_samples.into())
                .and_then(|band| extra_samples.get(band.checked_sub(first)?))
                .and_then(|&value| ExtraSamples::from_u16(value))
                .is_some_and(|extra| extra != ExtraSamples::Unspecified)
        }
        _ => false,
    }
}

/// What the samples of a source are.
#[derive(Debug, Clone, Copy)]
pub(super) struct SampleFormat {
    pub(super) sample_type: DecodingSampleType,
    photometric: PhotometricInterpretation,
    /// Not used for 8-bit sources, where [`alpha_band()`] is always alpha.
    has_alpha: bool,
}

impl SampleFormat {
    /// Return an error if [`convert_chunk()`] can't handle the format.
    pub(super) fn from_decoder<R: Read + Seek>(
        decoder: &mut Decoder<R>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let layout = decoder.image_chunk_buffer_layout(0)?;
        check_ycbcr_support(decoder)?;
        Ok(Self {
            sample_type: layout.sample_type.ok_or("unknown sample type")?,
            photometric: photometric_interpretation(decoder)?,
            has_alpha: has_alpha(decoder),
        })
    }
}

/// Whether all color bands have the nodata value, or any of them is NaN, which has no color.
fn is_nodata<T: Sample>(px: &[T], nodata: Option<[T; 3]>) -> bool {
    let color = color(px);
    color.iter().any(|v| v.to_f64().is_nan()) || nodata == Some(color)
}

fn stride(sample_count: usize, (width, height): (usize, usize)) -> usize {
    (sample_count / (width * height).max(1)).max(1)
}

/// Empty if no pixel is nodata.
fn nodata_mask<T: Sample>(data: &[T], stride: usize, nodata: Option<[T; 3]>) -> Vec<bool> {
    let can_be_nan = T::from_f64(f64::NAN).is_some();
    if nodata.is_none() && !can_be_nan {
        return Vec::new();
    }
    let mask: Vec<bool> = data
        .chunks_exact(stride)
        .map(|px| is_nodata(px, nodata))
        .collect();
    if mask.contains(&true) {
        mask
    } else {
        Vec::new()
    }
}

fn scale_samples<T: Sample>(
    data: &[T],
    stride: usize,
    range: ValueRange,
    has_alpha: bool,
) -> Vec<u8> {
    let mut scaled: Vec<u8> = data.iter().map(|v| range.scale(v.to_f64())).collect();
    if let Some(band) = alpha_band(stride) {
        let alpha_range = ValueRange {
            min: 0.0,
            max: T::OPAQUE,
        };
        for (px, scaled) in data
            .chunks_exact(stride)
            .zip(scaled.chunks_exact_mut(stride))
        {
            scaled[band] = if has_alpha {
                alpha_range.scale(px[band].to_f64())
            } else {
                255
            };
        }
    }
    scaled
}

/// Convert a chunk of `size` pixels from [`read_original_chunk()`].
pub(super) fn convert_chunk(
    chunk: DecodingResult,
    size: (usize, usize),
    format: SampleFormat,
    conversion: &SampleConversion,
) -> ChunkData {
    let white_is_zero = format.photometric == PhotometricInterpretation::WhiteIsZero;
    let (stride, data, nodata_mask) = match chunk {
        DecodingResult::U8(mut data) => {
            if format.photometric == PhotometricInterpretation::YCbCr {
                ycbcr_to_rgb(&mut data);
            }
            let stride = stride(data.len(), size);
            let nodata = nodata_for_samples(conversion.nodata, format.photometric);
            let mask = nodata_mask(&data, stride, nodata);
            if white_is_zero {
                invert(&mut data);
            }
            (stride, data, mask)
        }
        chunk => with_samples!(chunk, samples => {
            let stride = stride(samples.len(), size);
            let nodata = nodata_for_samples(conversion.nodata, format.photometric);
            let range = if white_is_zero {
                conversion.range.inverted()
            } else {
                conversion.range
            };
            (
                stride,
                scale_samples(&samples, stride, range, format.has_alpha),
                nodata_mask(&samples, stride, nodata),
            )
        }),
    };
    ChunkData {
        width: size.0,
        height: size.1,
        stride,
        data,
        nodata_mask,
    }
}

/// Range of the colors, without infinity, nodata and fully transparent pixels.
fn value_range_of_samples<T: Sample>(
    data: &[T],
    stride: usize,
    nodata: Option<[T; 3]>,
    has_alpha: bool,
) -> ValueRange {
    let alpha_band = alpha_band(stride).filter(|_| has_alpha);
    data.chunks_exact(stride)
        .filter(|px| !is_nodata(px, nodata))
        .filter(|px| alpha_band.is_none_or(|band| px[band].to_f64() > 0.0))
        .flat_map(|px| &px[..color_band_count(stride)])
        .map(|v| v.to_f64())
        .filter(|v| v.is_finite())
        .fold(ValueRange::EMPTY, |range, v| {
            range.union(ValueRange { min: v, max: v })
        })
}

/// Find the range of the values in all `sources`. This decodes all of their chunks.
fn scan_value_range(
    sources: &[&SourceFile],
    nodata: Option<NoDataSpec>,
) -> Result<ValueRange, String> {
    sources
        .par_iter()
        .flat_map(|source| {
            // A decoder can be used only by one thread, so each thread opens the file.
            let open = || Decoder::new(BufReader::new(File::open(&source.path)?));
            let read = |decoder: &mut TiffResult<Decoder<_>>, chunk_idx| match decoder {
                Ok(decoder) => read_original_chunk(decoder, chunk_idx, source.format)
                    .map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            (0..source.layout.chunk_count).into_par_iter().map_init(
                open,
                move |decoder, chunk_idx| {
                    let chunk = read(decoder, chunk_idx)
                        .map_err(|e| format!("{}: {e}", source.path.display()))?;
                    let size = source.layout.chunk_data_dimensions(chunk_idx);
                    Ok(with_samples!(chunk, samples => value_range_of_samples(
                        &samples,
                        stride(samples.len(), size),
                        nodata_for_samples(nodata, source.format.photometric),
                        source.format.has_alpha,
                    )))
                },
            )
        })
        .try_reduce(|| ValueRange::EMPTY, |a, b| Ok(a.union(b)))
}

/// Choose the nodata value: `cli_nodata` if provided, otherwise the one of the GDAL_NODATA tags
/// (only when all sources agree on a single value).
///
/// `sources` are the tag and the sample type of each source.
pub(super) fn resolve_nodata(
    cli_nodata: Option<NoDataSpec>,
    sources: &[(Option<&str>, DecodingSampleType)],
) -> Result<Option<NoDataSpec>, Box<dyn std::error::Error>> {
    if let Some(nodata) = cli_nodata {
        if !sources
            .iter()
            .any(|&(_, sample_type)| nodata_for_type(nodata, sample_type).is_some())
        {
            return Err("--nodata does not fit the sample type of any input file".into());
        }
        return Ok(Some(nodata));
    }

    let mut resolved = None;
    for &(tag, sample_type) in sources {
        let value = tag.unwrap_or_default().trim();
        let nodata = match parse_nodata(Some(value)) {
            Ok(None) => continue,
            Ok(Some(nodata)) => nodata_for_type(nodata, sample_type),
            Err(_) => None,
        };
        let Some(nodata) = nodata else {
            eprintln!("Warning: ignoring unsupported GDAL_NODATA value `{value}`");
            continue;
        };
        if *resolved.get_or_insert(nodata) != nodata {
            return Err(
                "conflicting GDAL_NODATA values across input sources; please specify --nodata"
                    .into(),
            );
        }
    }
    if resolved.is_some() {
        println!("Using GDAL_NODATA value from source(s)");
    }
    Ok(resolved)
}

/// Choose the range of values to scale to 8 bits: `cli_range` if provided, otherwise the minimum
/// and maximum of all sources that are not 8-bit.
pub(super) fn resolve_range(
    cli_range: Option<ValueRange>,
    sources: &[SourceFile],
    nodata: Option<NoDataSpec>,
) -> Result<ValueRange, Box<dyn std::error::Error>> {
    let scaled: Vec<&SourceFile> = sources
        .iter()
        .filter(|source| source.format.sample_type != DecodingSampleType::U8)
        .collect();
    if let Some(range) = cli_range {
        if scaled.len() < sources.len() {
            eprintln!("warning: --range is ignored for 8-bit input files");
        }
        return Ok(range);
    }
    if scaled.is_empty() {
        return Ok(ValueRange::EMPTY);
    }

    println!(
        "Scanning {} file(s) for the range of values... (specify --range to skip this)",
        scaled.len()
    );
    let range = scan_value_range(&scaled, nodata)?;
    if range == ValueRange::EMPTY {
        println!("No valid value found");
    } else {
        println!("Range of values: {range}");
    }
    Ok(range)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(min: f64, max: f64) -> ValueRange {
        ValueRange { min, max }
    }

    fn convert(
        chunk: DecodingResult,
        size: (usize, usize),
        has_alpha: bool,
        conversion: &SampleConversion,
    ) -> ChunkData {
        let format = SampleFormat {
            sample_type: DecodingSampleType::U8,
            photometric: PhotometricInterpretation::BlackIsZero,
            has_alpha,
        };
        convert_chunk(chunk, size, format, conversion)
    }

    #[test]
    fn range_is_parsed() {
        assert_eq!("0,4000".parse(), Ok(range(0.0, 4000.0)));
        assert_eq!(" -10.5 , 1e3 ".parse(), Ok(range(-10.5, 1000.0)));
        assert_eq!(
            range(-10.5, 1000.0).to_string().parse(),
            Ok(range(-10.5, 1000.0))
        );
        for invalid in [
            "", "1", "1,", "a,b", "1,2,3", "2,1", "1,1", "0,inf", "nan,1",
        ] {
            assert!(invalid.parse::<ValueRange>().is_err(), "{invalid}");
        }
    }

    #[test]
    fn values_are_scaled_and_clamped() {
        let r = range(-100.0, 410.0);
        let values = [-1e9, -100.0, 155.0, 410.0, f64::INFINITY];
        assert_eq!(values.map(|v| r.scale(v)), [0, 0, 128, 255, 255]);
        // 127.5 is rounded up, too.
        let inverted = values.map(|v| r.inverted().scale(v));
        assert_eq!(inverted, [255, 255, 128, 0, 0]);
        for r in [range(5.0, 5.0), ValueRange::EMPTY] {
            assert_eq!([r.scale(5.0), r.inverted().scale(5.0)], [0, 0]);
        }
    }

    #[test]
    fn nodata_must_fit_the_sample_type() {
        let fits = |v, t| nodata_for_type(NoDataSpec([v; 3]), t).is_some();
        for (value, sample_type, expected) in [
            (255.0, DecodingSampleType::U8, true),
            (256.0, DecodingSampleType::U8, false),
            (-9999.0, DecodingSampleType::U8, false),
            (0.5, DecodingSampleType::U8, false),
            (f64::NAN, DecodingSampleType::U8, false),
            (65535.0, DecodingSampleType::U16, true),
            (65535.0, DecodingSampleType::I16, false),
            (-32768.0, DecodingSampleType::I16, true),
            (0.5, DecodingSampleType::F32, true),
            (f64::NAN, DecodingSampleType::F32, true),
            (f64::MIN, DecodingSampleType::F32, false),
            (f64::MIN, DecodingSampleType::F64, true),
        ] {
            assert_eq!(
                fits(value, sample_type),
                expected,
                "{value} {sample_type:?}"
            );
        }

        // Different ways to write f32::MIN
        let parse = |v: &str| {
            let spec = crate::resample::parse_nodata(Some(v)).unwrap().unwrap();
            nodata_for_type(spec, DecodingSampleType::F32)
        };
        assert_eq!(parse("-3.40282347e+38"), parse("-3.4028234663852886e+38"));
        assert_eq!(parse("nan"), parse("NaN"));
        assert_ne!(parse("nan"), parse("0"));
    }

    #[test]
    fn nodata_is_matched_before_scaling() {
        // 1000 and 1001 have the same 8-bit value.
        let conversion = SampleConversion {
            nodata: Some(NoDataSpec([1000.0; 3])),
            range: range(0.0, 60000.0),
        };
        let chunk = DecodingResult::U16(vec![1000, 1001, 4, 60000]);
        let chunk = convert(chunk, (2, 2), false, &conversion);
        assert_eq!(chunk.data, [4, 4, 0, 255]);
        assert_eq!(chunk.nodata_mask, [true, false, false, false]);

        // In RGB, all bands must match.
        let chunk = DecodingResult::U16(vec![1000, 1000, 1000, 1000, 1000, 0]);
        let chunk = convert(chunk, (2, 1), false, &conversion);
        assert_eq!(chunk.nodata_mask, [true, false]);
    }

    #[test]
    fn nan_is_nodata() {
        let conversion = SampleConversion {
            nodata: None,
            range: range(0.0, 1.0),
        };
        let chunk = DecodingResult::F32(vec![0.0, f32::NAN, 1.0]);
        let chunk = convert(chunk, (3, 1), false, &conversion);
        assert_eq!(chunk.nodata_mask, [false, true, false]);
        assert_eq!((chunk.data[0], chunk.data[2]), (0, 255));
    }

    #[test]
    fn u8_is_not_scaled() {
        let conversion = SampleConversion {
            nodata: None,
            range: range(0.0, 10.0),
        };
        let data = vec![1, 2, 3, 4, 5, 6, 7, 8];
        let chunk = DecodingResult::U8(data.clone());
        let chunk = convert(chunk, (2, 1), false, &conversion);
        assert_eq!((chunk.stride, chunk.data), (4, data));
        assert!(chunk.nodata_mask.is_empty());
    }

    #[test]
    fn alpha_is_scaled_separately() {
        let conversion = SampleConversion {
            nodata: None,
            range: range(0.0, 1000.0),
        };
        let data = vec![0, 500, 1000, 65535, 0, 0, 0, 32768];
        for (has_alpha, expected) in [(true, [255, 128]), (false, [255, 255])] {
            let chunk = DecodingResult::U16(data.clone());
            let chunk = convert(chunk, (2, 1), has_alpha, &conversion);
            assert_eq!(chunk.data[..3], [0, 128, 255]);
            assert_eq!([chunk.data[3], chunk.data[7]], expected);
        }
    }

    #[test]
    fn value_range_has_only_visible_colors() {
        // Gray + alpha
        let data = [
            10.0,
            1.0,
            20.0,
            0.5,
            99.0,
            0.0,
            -9999.0,
            1.0,
            f32::INFINITY,
            1.0,
        ];
        let nodata = Some([-9999.0; 3]);
        assert_eq!(
            value_range_of_samples(&data, 2, nodata, true),
            range(10.0, 20.0)
        );
        // If the second band is not alpha, the pixel with 0 counts.
        assert_eq!(
            value_range_of_samples(&data, 2, nodata, false),
            range(10.0, 99.0)
        );
        // Only the first 3 of 5 bands are rendered.
        let data = [3_i16, 4, 5, -100, 100];
        assert_eq!(
            value_range_of_samples(&data, 5, None, false),
            range(3.0, 5.0)
        );
    }

    #[test]
    fn alpha_is_detected_from_extra_samples() {
        use tiff::encoder::{TiffEncoder, colortype};

        for (extra_samples, expected) in [
            (&[ExtraSamples::UnassociatedAlpha][..], true),
            (&[ExtraSamples::AssociatedAlpha], true),
            (&[ExtraSamples::Unspecified], false),
            // Gray + 3 bands. The last one is rendered as alpha.
            (&[ExtraSamples::Unspecified; 3], false),
            (
                &[
                    ExtraSamples::Unspecified,
                    ExtraSamples::Unspecified,
                    ExtraSamples::UnassociatedAlpha,
                ],
                true,
            ),
        ] {
            let mut file = std::io::Cursor::new(Vec::new());
            let mut encoder = TiffEncoder::new(&mut file).unwrap();
            let mut image = encoder.new_image::<colortype::Gray16>(1, 1).unwrap();
            image.extra_samples(extra_samples).unwrap();
            image.write_data(&vec![0; 1 + extra_samples.len()]).unwrap();
            file.set_position(0);
            let mut decoder = Decoder::new(file).unwrap();
            assert_eq!(has_alpha(&mut decoder), expected, "{extra_samples:?}");
        }
    }

    #[test]
    fn nodata_tags_must_agree() {
        use DecodingSampleType::{F32, F64, I16, U8};
        let resolve = |tags: &[(&'static str, DecodingSampleType)]| {
            let tags: Vec<_> = tags
                .iter()
                .map(|&(tag, sample_type)| (Some(tag), sample_type))
                .collect();
            resolve_nodata(None, &tags).map(|nodata| nodata.map(|nodata| nodata.0[0]))
        };
        assert_eq!(resolve(&[("", U8)]).unwrap(), None);
        assert_eq!(resolve(&[("0", U8), ("0.0", F32)]).unwrap(), Some(0.0));
        // Values that a file can't have are ignored.
        assert_eq!(resolve(&[("-9999", U8), ("0", U8)]).unwrap(), Some(0.0));
        // The same value with a different precision
        let tags = [("-3.40282347e+38", F32), ("-3.4028234663852886e+38", F64)];
        assert_eq!(resolve(&tags).unwrap(), Some(f64::from(f32::MIN)));
        assert!(
            resolve(&[("nan", F32), ("nan", F64)])
                .unwrap()
                .unwrap()
                .is_nan()
        );
        assert!(resolve(&[("-9999", I16), ("-32768", I16)]).is_err());
    }
}
