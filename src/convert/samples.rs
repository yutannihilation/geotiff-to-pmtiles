//! Conversion of decoded samples to 8 bits.
//!
//! 8-bit samples are used as they are. Samples of all other types are scaled linearly from one
//! [`ValueRange`] to 0-255. It has to be the same for all chunks of all sources. Otherwise, there
//! would be seams between them.
//!
//! Nodata is matched before scaling, because different values can have the same 8-bit value.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::str::FromStr;

use half::f16;
use rayon::prelude::*;
use tiff::decoder::{ChunkType, Decoder, DecodingResult, DecodingSampleType, Limits};
use tiff::tags::{ExtraSamples, PhotometricInterpretation, Tag};
use tiff::{ColorType, TiffResult};

use super::cache::ChunkData;
use super::source::{SourceFile, check_ycbcr_support, ycbcr_to_rgb};
use crate::resample::{NoDataSpec, NoDataValue, parse_nodata};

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

    /// Everything is 0 if the range is empty or a single value.
    fn scale(self, value: f64) -> u8 {
        if self.min >= self.max {
            return 0;
        }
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
    /// The nodata value as it is stored in a file of this type. `None` if it can't be stored.
    fn from_nodata(value: NoDataValue) -> Option<Self>;
    /// What the `tiff` crate does to samples if 0 is white.
    fn invert(self) -> Self;
}

macro_rules! impl_sample_for_integers {
    ($($t:ty: $opaque:expr),*) => {$(
        impl Sample for $t {
            const OPAQUE: f64 = $opaque as f64;
            fn to_f64(self) -> f64 {
                self as f64
            }
            fn from_nodata(value: NoDataValue) -> Option<Self> {
                value.integer?.try_into().ok()
            }
            fn invert(self) -> Self {
                !self
            }
        }
    )*};
}
impl_sample_for_integers!(
    u8: u8::MAX, u16: u16::MAX, u32: 255, u64: 255,
    i8: i8::MAX, i16: i16::MAX, i32: 255, i64: 255
);

macro_rules! impl_sample_for_floats {
    ($($t:ty: $from_nodata:expr),*) => {$(
        impl Sample for $t {
            const OPAQUE: f64 = 1.0;
            fn to_f64(self) -> f64 {
                self.into()
            }
            fn from_nodata(value: NoDataValue) -> Option<Self> {
                $from_nodata(value.float)
            }
            fn invert(self) -> Self {
                <$t>::from(1_i8) - self
            }
        }
    )*};
}
impl_sample_for_floats!(
    // Like GDAL, clamp values such as the minimum of f32, which is common as nodata.
    f16: |v: f64| Some(f16::from_f64(if v.is_finite() {
        v.clamp(f16::MIN.into(), f16::MAX.into())
    } else {
        v
    })),
    f32: |v: f64| Some(v as f32).filter(|rounded| rounded.is_infinite() == v.is_infinite()),
    f64: Some
);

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
            DecodingResult::F16($samples) => $body,
            DecodingResult::F32($samples) => $body,
            DecodingResult::F64($samples) => $body,
        }
    };
}

fn nodata_as<T: Sample>(nodata: NoDataSpec) -> Option<[T; 3]> {
    let [r, g, b] = nodata.0.map(T::from_nodata);
    Some([r?, g?, b?])
}

/// Evaluate `$body` with the type of the samples as `$t`.
macro_rules! with_sample_type {
    ($sample_type:expr, $t:ident => $body:expr) => {
        match $sample_type {
            DecodingSampleType::U8 => {
                type $t = u8;
                $body
            }
            DecodingSampleType::U16 => {
                type $t = u16;
                $body
            }
            DecodingSampleType::U32 => {
                type $t = u32;
                $body
            }
            DecodingSampleType::U64 => {
                type $t = u64;
                $body
            }
            DecodingSampleType::I8 => {
                type $t = i8;
                $body
            }
            DecodingSampleType::I16 => {
                type $t = i16;
                $body
            }
            DecodingSampleType::I32 => {
                type $t = i32;
                $body
            }
            DecodingSampleType::I64 => {
                type $t = i64;
                $body
            }
            DecodingSampleType::F16 => {
                type $t = f16;
                $body
            }
            DecodingSampleType::F32 => {
                type $t = f32;
                $body
            }
            DecodingSampleType::F64 => {
                type $t = f64;
                $body
            }
        }
    };
}

/// Whether a file of the sample type can have the nodata value.
fn nodata_fits(nodata: NoDataSpec, sample_type: DecodingSampleType) -> bool {
    with_sample_type!(sample_type, T => nodata_as::<T>(nodata).is_some())
}

/// Whether two nodata values are the same in a file of the sample type.
fn is_same_nodata(a: NoDataSpec, b: NoDataSpec, sample_type: DecodingSampleType) -> bool {
    fn is_same<T: Sample>(a: NoDataSpec, b: NoDataSpec) -> bool {
        let (Some(a), Some(b)) = (nodata_as::<T>(a), nodata_as::<T>(b)) else {
            return false;
        };
        let is_nan = |v: T| v.to_f64().is_nan();
        a.into_iter()
            .zip(b)
            .all(|(a, b)| a == b || (is_nan(a) && is_nan(b)))
    }
    with_sample_type!(sample_type, T => is_same::<T>(a, b))
}

/// RGB of a pixel. Gray is R = G = B.
pub(super) fn color<T: Copy>(px: &[T]) -> [T; 3] {
    match px[..] {
        [r, g, b, ..] => [r, g, b],
        _ => [px[0]; 3],
    }
}

/// The band that is alpha in 8-bit chunks.
pub(super) fn alpha_band(stride: usize) -> Option<usize> {
    match stride {
        0 | 1 | 3 => None,
        2 => Some(1),
        _ => Some(3),
    }
}

/// The first band that is tagged as alpha. In a multi-band TIFF, the other ones can be anything,
/// e.g. near infrared.
fn find_alpha<R: Read + Seek>(
    decoder: &mut Decoder<R>,
) -> Result<Option<usize>, Box<dyn std::error::Error>> {
    let Some(extra_samples) = decoder.find_tag(Tag::ExtraSamples)? else {
        return Ok(None);
    };
    let extra_samples = extra_samples.into_u16_vec()?;
    let is_alpha = |&value: &u16| {
        ExtraSamples::from_u16(value).is_some_and(|extra| extra != ExtraSamples::Unspecified)
    };
    // They describe the last bands.
    let band_count = decoder.get_tag_u32(Tag::SamplesPerPixel).unwrap_or(1) as usize;
    let first = band_count.saturating_sub(extra_samples.len());
    // In RGB, the `tiff` crate drops the extra bands unless the first one is alpha.
    let decoded = usize::from(decoder.colortype()?.num_samples());
    Ok(extra_samples
        .iter()
        .position(is_alpha)
        .map(|i| first + i)
        .filter(|band| (1..decoded).contains(band)))
}

/// What the samples of a source are.
#[derive(Debug, Clone)]
pub(super) struct SampleFormat {
    pub(super) sample_type: DecodingSampleType,
    is_ycbcr: bool,
    // The fields below are not used for 8-bit sources, whose samples are used as they are decoded.
    /// The band that is alpha
    alpha: Option<usize>,
    /// Whether 0 is white. In this case, the `tiff` crate inverts the samples.
    is_inverted: bool,
    /// Chunks that are not in the file. GDAL can omit them if they have only nodata or 0.
    missing_chunks: HashSet<u32>,
}

impl SampleFormat {
    /// Return an error if [`convert_chunk()`] can't handle the format.
    pub(super) fn from_decoder<R: Read + Seek>(
        decoder: &mut Decoder<R>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let layout = decoder.image_chunk_buffer_layout(0)?;
        check_ycbcr_support(decoder)?;
        let mut format = Self {
            sample_type: layout.sample_type.ok_or("unknown sample type")?,
            is_ycbcr: matches!(decoder.colortype()?, ColorType::YCbCr(_)),
            alpha: None,
            is_inverted: false,
            missing_chunks: HashSet::new(),
        };
        if format.sample_type != DecodingSampleType::U8 {
            format.alpha = find_alpha(decoder)?;
            format.is_inverted = decoder.get_tag_u32(Tag::PhotometricInterpretation)?
                == u32::from(PhotometricInterpretation::WhiteIsZero.to_u16());
            let offsets = decoder.get_tag_u64_vec(match decoder.get_chunk_type() {
                ChunkType::Strip => Tag::StripOffsets,
                ChunkType::Tile => Tag::TileOffsets,
            })?;
            format.missing_chunks = (0..)
                .zip(offsets)
                .filter(|&(_, offset)| offset == 0)
                .map(|(chunk_idx, _)| chunk_idx)
                .collect();
        }
        Ok(format)
    }

    /// Read a chunk with its original samples. `None` if all of them are nodata.
    pub(super) fn read_chunk<R: Read + Seek>(
        &self,
        decoder: &mut Decoder<R>,
        chunk_idx: u32,
        nodata: Option<NoDataSpec>,
    ) -> TiffResult<Option<DecodingResult>> {
        if self.missing_chunks.contains(&chunk_idx) {
            if nodata.is_some_and(|nodata| nodata_fits(nodata, self.sample_type)) {
                return Ok(None);
            }
            let layout = decoder.image_chunk_buffer_layout(chunk_idx)?;
            let mut zeros = DecodingResult::U8(Vec::new());
            zeros.resize_to(&layout, &Limits::default())?;
            return Ok(Some(zeros));
        }
        let mut chunk = decoder.read_chunk(chunk_idx)?;
        if self.is_inverted {
            with_samples!(&mut chunk, samples => samples.iter_mut().for_each(|v| *v = v.invert()));
        }
        Ok(Some(chunk))
    }

    /// The nodata value in the samples of [`Self::read_chunk()`].
    fn nodata<T: Sample>(&self, nodata: Option<NoDataSpec>) -> Option<[T; 3]> {
        let nodata = nodata_as::<T>(nodata?)?;
        // Floats can change slightly if they are inverted twice.
        Some(if self.is_inverted {
            nodata.map(|v| v.invert().invert())
        } else {
            nodata
        })
    }
}

/// The samples of a chunk and which ones of them are rendered.
#[derive(Clone, Copy)]
struct Pixels<'a, T> {
    samples: &'a [T],
    /// Number of bands
    stride: usize,
    alpha: Option<usize>,
}

impl<'a, T: Sample> Pixels<'a, T> {
    fn new(samples: &'a [T], (width, height): (usize, usize), alpha: Option<usize>) -> Self {
        Self {
            samples,
            stride: (samples.len() / (width * height).max(1)).max(1),
            alpha,
        }
    }

    /// Number of bands that are color. They are the first ones.
    fn color_band_count(self) -> usize {
        if self.alpha.unwrap_or(self.stride) >= 3 {
            3
        } else {
            1
        }
    }

    /// The color bands and alpha of each pixel
    fn iter(self) -> impl Iterator<Item = (&'a [T], Option<T>)> {
        let color_band_count = self.color_band_count();
        self.samples
            .chunks_exact(self.stride)
            .map(move |px| (&px[..color_band_count], self.alpha.map(|band| px[band])))
    }
}

/// Whether all color bands have the nodata value, or any of them is NaN, which has no color.
fn is_nodata<T: Sample>(color_bands: &[T], nodata: Option<[T; 3]>) -> bool {
    let color = color(color_bands);
    color.iter().any(|v| v.to_f64().is_nan()) || nodata == Some(color)
}

/// Empty if no pixel is nodata.
fn nodata_mask<T: Sample>(pixels: Pixels<T>, nodata: Option<[T; 3]>) -> Vec<bool> {
    let can_be_nan = T::from_nodata(f64::NAN.into()).is_some();
    if nodata.is_none() && !can_be_nan {
        return Vec::new();
    }
    let mask: Vec<bool> = pixels
        .iter()
        .map(|(color, _)| is_nodata(color, nodata))
        .collect();
    if mask.contains(&true) {
        mask
    } else {
        Vec::new()
    }
}

/// Scale the bands that are rendered. Return the number of them, too.
fn scale_samples<T: Sample>(
    pixels: Pixels<T>,
    range: ValueRange,
    is_inverted: bool,
) -> (usize, Vec<u8>) {
    let alpha_range = ValueRange {
        min: 0.0,
        max: T::OPAQUE,
    };
    let scale = |v: &T| {
        let scaled = range.scale(v.to_f64());
        if is_inverted { 255 - scaled } else { scaled }
    };
    let stride = pixels.color_band_count() + usize::from(pixels.alpha.is_some());
    if stride == pixels.stride && pixels.alpha.is_none() {
        // All samples are color.
        return (stride, pixels.samples.iter().map(scale).collect());
    }
    let mut scaled = Vec::with_capacity(pixels.samples.len() / pixels.stride * stride);
    for (color, alpha) in pixels.iter() {
        scaled.extend(color.iter().map(scale));
        scaled.extend(alpha.map(|v| alpha_range.scale(v.to_f64())));
    }
    (stride, scaled)
}

/// Convert a chunk of `size` pixels that was read with [`SampleFormat::read_chunk()`].
pub(super) fn convert_chunk(
    chunk: DecodingResult,
    size: (usize, usize),
    format: &SampleFormat,
    conversion: &SampleConversion,
) -> ChunkData {
    let (stride, data, nodata_mask) = match chunk {
        DecodingResult::U8(mut data) => {
            if format.is_ycbcr {
                ycbcr_to_rgb(&mut data);
            }
            let mut pixels = Pixels::new(&data, size, None);
            pixels.alpha = alpha_band(pixels.stride);
            let mask = nodata_mask(pixels, format.nodata(conversion.nodata));
            (pixels.stride, data, mask)
        }
        chunk => with_samples!(chunk, samples => {
            let pixels = Pixels::new(&samples, size, format.alpha);
            let (stride, data) = scale_samples(pixels, conversion.range, format.is_inverted);
            (stride, data, nodata_mask(pixels, format.nodata(conversion.nodata)))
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
fn value_range_of_pixels<T: Sample>(pixels: Pixels<T>, nodata: Option<[T; 3]>) -> ValueRange {
    pixels
        .iter()
        .filter(|(color, alpha)| {
            !is_nodata(color, nodata) && alpha.is_none_or(|alpha| alpha.to_f64() > 0.0)
        })
        // A pixel can have nodata in only some of the bands.
        .flat_map(|(color, _)| {
            let is_value = move |band: usize, v: T| nodata.is_none_or(|nodata| nodata[band] != v);
            color
                .iter()
                .enumerate()
                .filter(move |&(band, &v)| is_value(band, v))
        })
        .map(|(_, v)| v.to_f64())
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
                Ok(decoder) => source
                    .format
                    .read_chunk(decoder, chunk_idx, nodata)
                    .map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            (0..source.layout.chunk_count).into_par_iter().map_init(
                open,
                move |decoder, chunk_idx| {
                    let chunk = read(decoder, chunk_idx)
                        .map_err(|e| format!("{}: {e}", source.path.display()))?;
                    let Some(chunk) = chunk else {
                        return Ok(ValueRange::EMPTY);
                    };
                    let size = source.layout.chunk_data_dimensions(chunk_idx);
                    let format = &source.format;
                    Ok(with_samples!(chunk, samples => value_range_of_pixels(
                        Pixels::new(&samples, size, format.alpha),
                        format.nodata(nodata),
                    )))
                },
            )
        })
        .try_reduce(|| ValueRange::EMPTY, |a, b| Ok(a.union(b)))
}

/// Choose the nodata value: `cli_nodata` if provided, otherwise the one of the GDAL_NODATA tags
/// (only when all sources agree on a single value).
///
/// It is not rounded to the sample types. That depends on the source.
///
/// `sources` are the tag and the sample type of each source.
pub(super) fn resolve_nodata(
    cli_nodata: Option<NoDataSpec>,
    sources: &[(Option<&str>, DecodingSampleType)],
) -> Result<Option<NoDataSpec>, Box<dyn std::error::Error>> {
    if let Some(nodata) = cli_nodata {
        if !sources
            .iter()
            .any(|&(_, sample_type)| nodata_fits(nodata, sample_type))
        {
            return Err("--nodata does not fit the sample type of any input file".into());
        }
        return Ok(Some(nodata));
    }

    let mut tags = Vec::with_capacity(sources.len());
    for &(tag, sample_type) in sources {
        let value = tag.unwrap_or_default().trim();
        match parse_nodata(Some(value)) {
            Ok(None) => {}
            Ok(Some(nodata)) if nodata_fits(nodata, sample_type) => {
                tags.push((nodata, sample_type))
            }
            _ => eprintln!("Warning: ignoring unsupported GDAL_NODATA value `{value}`"),
        }
    }
    // The same value can be written with a different precision, so take the most precise one.
    let precision = |sample_type| match sample_type {
        DecodingSampleType::F16 => 0,
        DecodingSampleType::F32 => 1,
        DecodingSampleType::F64 => 2,
        _ => 3,
    };
    let Some(&(nodata, _)) = tags.iter().max_by_key(|(_, t)| precision(*t)) else {
        return Ok(None);
    };
    if !tags.iter().all(|&(tag, t)| is_same_nodata(nodata, tag, t)) {
        return Err(
            "conflicting GDAL_NODATA values across input sources; please specify --nodata".into(),
        );
    }
    println!("Using GDAL_NODATA value from source(s)");
    Ok(Some(nodata))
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

    fn nodata(value: &str) -> NoDataSpec {
        parse_nodata(Some(value)).unwrap().unwrap()
    }

    fn convert(
        chunk: DecodingResult,
        size: (usize, usize),
        alpha: Option<usize>,
        conversion: &SampleConversion,
    ) -> ChunkData {
        let format = SampleFormat {
            sample_type: DecodingSampleType::U8,
            is_ycbcr: false,
            alpha,
            is_inverted: false,
            missing_chunks: HashSet::new(),
        };
        convert_chunk(chunk, size, &format, conversion)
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
        let scaled = [-1e9, -100.0, 155.0, 410.0, f64::INFINITY].map(|v| r.scale(v));
        assert_eq!(scaled, [0, 0, 128, 255, 255]);
        assert_eq!(range(5.0, 5.0).scale(5.0), 0);
        assert_eq!(ValueRange::EMPTY.scale(5.0), 0);
    }

    #[test]
    fn nodata_must_fit_the_sample_type() {
        use DecodingSampleType::*;
        for (value, sample_type, expected) in [
            ("255", U8, true),
            ("256", U8, false),
            ("-9999", U8, false),
            ("0.5", U8, false),
            ("nan", U8, false),
            ("65535", U16, true),
            ("65535", I16, false),
            ("-32768", I16, true),
            ("18446744073709551615", U64, true),
            ("18446744073709551616", U64, false),
            ("0.5", F32, true),
            ("nan", F32, true),
            ("-1.7976931348623157e+308", F32, false),
            ("-1.7976931348623157e+308", F64, true),
            ("-3.4028234663852886e+38", F16, true),
        ] {
            assert_eq!(
                nodata_fits(nodata(value), sample_type),
                expected,
                "{value} {sample_type:?}"
            );
        }
    }

    #[test]
    fn nodata_is_compared_as_it_is_stored() {
        use DecodingSampleType::*;
        for (a, b, sample_type, expected) in [
            // Different ways to write f32::MIN
            ("-3.40282347e+38", "-3.4028234663852886e+38", F32, true),
            ("-3.40282347e+38", "-3.4028234663852886e+38", F64, false),
            ("nan", "NaN", F32, true),
            ("nan", "0", F32, false),
            ("-9999", "-10000", F16, true),
            ("-9999", "-10000", F32, false),
            // The same as f64
            ("-9007199254740993", "-9007199254740992", I64, false),
        ] {
            assert_eq!(
                is_same_nodata(nodata(a), nodata(b), sample_type),
                expected,
                "{a} {b} {sample_type:?}"
            );
        }
    }

    #[test]
    fn nodata_is_rounded_to_the_sample_type() {
        let mask = |value, chunk| {
            let conversion = SampleConversion {
                nodata: Some(nodata(value)),
                range: range(0.0, 1.0),
            };
            convert(chunk, (2, 1), None, &conversion).nodata_mask
        };
        let f16s = |values: [f64; 2]| DecodingResult::F16(values.map(f16::from_f64).to_vec());
        // GDAL converts these values in the same way.
        assert_eq!(mask("-9999", f16s([-10000.0, 1.0])), [true, false]);
        let f32_min = "-3.4028234663852886e+38";
        assert_eq!(mask(f32_min, f16s([-65504.0, 1.0])), [true, false]);
        // f64 can't have this integer.
        let value = -9007199254740993;
        let chunk = DecodingResult::I64(vec![value, value + 1]);
        assert_eq!(mask(&value.to_string(), chunk), [true, false]);
    }

    #[test]
    fn nodata_is_matched_before_scaling() {
        // 1000 and 1001 have the same 8-bit value.
        let conversion = SampleConversion {
            nodata: Some(nodata("1000")),
            range: range(0.0, 60000.0),
        };
        let chunk = DecodingResult::U16(vec![1000, 1001, 4, 60000]);
        let chunk = convert(chunk, (2, 2), None, &conversion);
        assert_eq!(chunk.data, [4, 4, 0, 255]);
        assert_eq!(chunk.nodata_mask, [true, false, false, false]);

        // In RGB, all bands must match.
        let chunk = DecodingResult::U16(vec![1000, 1000, 1000, 1000, 1000, 0]);
        let chunk = convert(chunk, (2, 1), None, &conversion);
        assert_eq!(chunk.nodata_mask, [true, false]);
    }

    #[test]
    fn nan_is_nodata() {
        let conversion = SampleConversion {
            nodata: None,
            range: range(0.0, 1.0),
        };
        let chunk = DecodingResult::F32(vec![0.0, f32::NAN, 1.0]);
        let chunk = convert(chunk, (3, 1), None, &conversion);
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
        let chunk = convert(chunk, (2, 1), None, &conversion);
        assert_eq!((chunk.stride, chunk.data), (4, data));
        assert!(chunk.nodata_mask.is_empty());
    }

    #[test]
    fn alpha_is_scaled_separately() {
        let conversion = SampleConversion {
            nodata: None,
            range: range(0.0, 1000.0),
        };
        // RGB + near infrared + alpha
        let data = vec![0, 500, 1000, 700, 65535, 0, 0, 0, 700, 32768];
        for (alpha, stride, expected) in [
            (Some(4), 4, &[0, 128, 255, 255, 0, 0, 0, 128][..]),
            (None, 3, &[0, 128, 255, 0, 0, 0]),
            // Gray + alpha + 3 bands
            (Some(1), 2, &[0, 2, 0, 0]),
        ] {
            let chunk = DecodingResult::U16(data.clone());
            let chunk = convert(chunk, (2, 1), alpha, &conversion);
            assert_eq!((chunk.stride, &chunk.data[..]), (stride, expected));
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
        let pixels = |alpha| Pixels::new(&data, (data.len() / 2, 1), alpha);
        assert_eq!(
            value_range_of_pixels(pixels(Some(1)), nodata),
            range(10.0, 20.0)
        );
        // If the second band is not alpha, the pixel with 0 counts.
        assert_eq!(
            value_range_of_pixels(pixels(None), nodata),
            range(10.0, 99.0)
        );
        // Only the first 3 of 5 bands are rendered.
        let data = [3_i16, 4, 5, -100, 100];
        let pixels = Pixels::new(&data, (1, 1), None);
        assert_eq!(value_range_of_pixels(pixels, None), range(3.0, 5.0));
        // Only one band has nodata.
        let nodata = Some([1, 4, 2]);
        assert_eq!(value_range_of_pixels(pixels, nodata), range(3.0, 5.0));
        let nodata = Some([1, 2, 5]);
        assert_eq!(value_range_of_pixels(pixels, nodata), range(3.0, 4.0));
    }

    #[test]
    fn alpha_is_detected_from_extra_samples() {
        use ExtraSamples::{AssociatedAlpha, UnassociatedAlpha, Unspecified};
        use tiff::encoder::{TiffEncoder, colortype};

        fn alpha<C: colortype::ColorType<Inner = u16>>(
            extra_samples: &[ExtraSamples],
        ) -> Option<usize> {
            let mut file = std::io::Cursor::new(Vec::new());
            let mut encoder = TiffEncoder::new(&mut file).unwrap();
            let mut image = encoder.new_image::<C>(1, 1).unwrap();
            if !extra_samples.is_empty() {
                image.extra_samples(extra_samples).unwrap();
            }
            let band_count = C::BITS_PER_SAMPLE.len() + extra_samples.len();
            image.write_data(&vec![0; band_count]).unwrap();
            file.set_position(0);
            find_alpha(&mut Decoder::new(file).unwrap()).unwrap()
        }

        for (extra_samples, expected) in [
            (&[][..], None),
            (&[UnassociatedAlpha][..], Some(1)),
            (&[AssociatedAlpha], Some(1)),
            (&[Unspecified], None),
            (&[Unspecified; 3], None),
            (&[Unspecified, Unspecified, UnassociatedAlpha], Some(3)),
            // RGB + near infrared + alpha
            (
                &[Unspecified, Unspecified, Unspecified, UnassociatedAlpha],
                Some(4),
            ),
        ] {
            let alpha = alpha::<colortype::Gray16>(extra_samples);
            assert_eq!(alpha, expected, "gray + {extra_samples:?}");
        }
        for (extra_samples, expected) in [
            (&[UnassociatedAlpha][..], Some(3)),
            (&[UnassociatedAlpha, Unspecified], Some(3)),
            (&[Unspecified], None),
            // The `tiff` crate doesn't decode alpha here.
            (&[Unspecified, UnassociatedAlpha], None),
        ] {
            let alpha = alpha::<colortype::RGB16>(extra_samples);
            assert_eq!(alpha, expected, "RGB + {extra_samples:?}");
        }
        // Four bands without the tag
        assert_eq!(alpha::<colortype::RGBA16>(&[]), None);
    }

    #[test]
    fn nodata_tags_must_agree() {
        use DecodingSampleType::{F16, F32, F64, I16, I64, U8};
        let resolve = |tags: &[(&'static str, DecodingSampleType)]| {
            let tags: Vec<_> = tags
                .iter()
                .map(|&(tag, sample_type)| (Some(tag), sample_type))
                .collect();
            resolve_nodata(None, &tags).map(|nodata| nodata.map(|nodata| nodata.0[0].float))
        };
        assert_eq!(resolve(&[("", U8)]).unwrap(), None);
        assert_eq!(resolve(&[("0", U8), ("0.0", F32)]).unwrap(), Some(0.0));
        // Values that a file can't have are ignored.
        assert_eq!(resolve(&[("-9999", U8), ("0", U8)]).unwrap(), Some(0.0));
        // The same value with a different precision
        for (tags, expected) in [
            (
                [("-3.40282347e+38", F32), ("-3.4028234663852886e+38", F64)],
                f64::from(f32::MIN),
            ),
            ([("-9999.9", F32), ("-9999.9", F64)], -9999.9),
            ([("-9999.9", F64), ("-9999.900390625", F32)], -9999.9),
            ([("-9999", F16), ("-9999", F32)], -9999.0),
        ] {
            assert_eq!(resolve(&tags).unwrap(), Some(expected), "{tags:?}");
        }
        let tags = [("-9007199254740993", I64), ("-9007199254740993", F64)];
        assert!(resolve(&tags).is_ok());
        assert!(
            resolve(&[("nan", F32), ("nan", F64)])
                .unwrap()
                .unwrap()
                .is_nan()
        );
        assert!(resolve(&[("-9999", I16), ("-32768", I16)]).is_err());
        assert!(resolve(&[("-9999", F32), ("-9999.9", F64)]).is_err());
    }
}
