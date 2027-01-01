//! Conversion of decoded samples to 8 bits.
//!
//! Unsigned 8-bit samples are used as they are. Samples of all other types are scaled linearly
//! from one [`ValueRange`] to 0-255. It has to be the same for all chunks of all sources.
//! Otherwise, there would be seams between them.
//!
//! Nodata is matched before scaling, because different values can have the same 8-bit value.
//!
//! Only the bands that are rendered are kept: gray or RGB, followed by alpha if there is any.

use std::io::{Read, Seek};
use std::str::FromStr;

use rayon::prelude::*;
use tiff::decoder::{Decoder, DecodingResult, DecodingSampleType};
use tiff::tags::{ExtraSamples, Tag};
use tiff::{ColorType, TiffResult};

use super::cache::ChunkData;
use super::decoder::{TiffDecoder, open_decoder};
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
    /// `None` if the type doesn't have the value. Floats are rounded to the precision of the type.
    fn from_f64(value: f64) -> Option<Self>;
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
}

impl Sample for f64 {
    const OPAQUE: f64 = 1.0;
    fn to_f64(self) -> f64 {
        self
    }
    fn from_f64(value: f64) -> Option<Self> {
        Some(value)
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

/// Number of color bands of a chunk with `stride` bands, which are the first ones.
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

/// The alpha band of a chunk with `stride` bands.
pub(super) fn alpha_band(stride: usize) -> Option<usize> {
    matches!(stride, 2 | 4).then(|| stride - 1)
}

/// The bands of a file that are rendered: the first 3 bands that are not alpha as RGB, or only
/// the first one as gray if there are fewer, and the first alpha band, wherever it is.
///
/// Alpha is what the `ExtraSamples` tag says. Other bands can be anything, e.g. near infrared.
/// Like in GDAL, there is no alpha if the tag is missing. The exception is RGB with a 4th band,
/// which the `tiff` crate reads as RGBA.
fn rendered_bands<R: Read + Seek>(decoder: &mut Decoder<R>) -> TiffResult<Vec<usize>> {
    let color_type = decoder.colortype()?;
    let band_count = usize::from(color_type.num_samples());
    let extra_samples: Vec<u16> = decoder
        .find_tag_unsigned_vec(Tag::ExtraSamples)?
        .unwrap_or_default();
    // They describe the last bands.
    let first_extra = decoder
        .find_tag_unsigned(Tag::SamplesPerPixel)?
        .unwrap_or(1_usize)
        .saturating_sub(extra_samples.len());
    let mut alpha_bands: Vec<usize> = (first_extra..band_count)
        .zip(extra_samples)
        .filter(|&(_, value)| {
            ExtraSamples::from_u16(value).is_some_and(|extra| extra != ExtraSamples::Unspecified)
        })
        .map(|(band, _)| band)
        .collect();
    if alpha_bands.is_empty() && matches!(color_type, ColorType::RGBA(_)) {
        alpha_bands.push(3);
    }

    let mut bands: Vec<usize> = (0..band_count)
        .filter(|band| !alpha_bands.contains(band))
        .collect();
    bands.truncate(color_band_count(bands.len()));
    bands.extend(alpha_bands.first());
    Ok(bands)
}

/// What the samples of a source are.
#[derive(Debug, Clone)]
pub(super) struct SampleFormat {
    pub(super) sample_type: DecodingSampleType,
    is_ycbcr: bool,
    /// See [`rendered_bands()`].
    bands: Vec<usize>,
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
            is_ycbcr: matches!(decoder.colortype()?, ColorType::YCbCr(_)),
            bands: rendered_bands(decoder)?,
        })
    }

    /// Keep only the bands that are rendered, in this order.
    fn select_bands<T: Sample>(&self, data: Vec<T>, (width, height): (usize, usize)) -> Vec<T> {
        let pixel_count = (width * height).max(1);
        let band_count = (data.len() / pixel_count).max(1);
        if self.bands.iter().copied().eq(0..band_count) {
            return data;
        }
        let mut selected = Vec::with_capacity(pixel_count * self.bands.len());
        for px in data.chunks_exact(band_count) {
            selected.extend(self.bands.iter().map(|&band| px[band]));
        }
        selected
    }
}

/// Whether all color bands have the nodata value, or any of them is NaN, which has no color.
fn is_nodata<T: Sample>(px: &[T], nodata: Option<[T; 3]>) -> bool {
    let color = color(px);
    color.iter().any(|v| v.to_f64().is_nan()) || nodata == Some(color)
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

fn scale_samples<T: Sample>(data: &[T], stride: usize, range: ValueRange) -> Vec<u8> {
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
            scaled[band] = alpha_range.scale(px[band].to_f64());
        }
    }
    scaled
}

/// Convert a decoded chunk of `size` pixels.
pub(super) fn convert_chunk(
    chunk: DecodingResult,
    size: (usize, usize),
    format: &SampleFormat,
    conversion: &SampleConversion,
) -> ChunkData {
    let stride = format.bands.len();
    let (data, nodata_mask) = match chunk {
        DecodingResult::U8(mut data) => {
            if format.is_ycbcr {
                ycbcr_to_rgb(&mut data);
            }
            let data = format.select_bands(data, size);
            let mask = nodata_mask(&data, stride, conversion.nodata.and_then(nodata_as));
            (data, mask)
        }
        chunk => with_samples!(chunk, samples => {
            let samples = format.select_bands(samples, size);
            (
                scale_samples(&samples, stride, conversion.range),
                nodata_mask(&samples, stride, conversion.nodata.and_then(nodata_as)),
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
) -> ValueRange {
    let alpha_band = alpha_band(stride);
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
            let open = || open_decoder(&source.path);
            let read = |decoder: &mut TiffResult<TiffDecoder>, chunk_idx| match decoder {
                Ok(decoder) => decoder.read_chunk(chunk_idx).map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            (0..source.layout.chunk_count).into_par_iter().map_init(
                open,
                move |decoder, chunk_idx| {
                    let chunk = read(decoder, chunk_idx)
                        .map_err(|e| format!("{}: {e}", source.path.display()))?;
                    let size = source.layout.chunk_data_dimensions(chunk_idx);
                    Ok(with_samples!(chunk, samples => value_range_of_samples(
                        &source.format.select_bands(samples, size),
                        source.format.bands.len(),
                        nodata.and_then(nodata_as),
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
        bands: &[usize],
        conversion: &SampleConversion,
    ) -> ChunkData {
        let format = SampleFormat {
            sample_type: DecodingSampleType::U8,
            is_ycbcr: false,
            bands: bands.to_vec(),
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
        let chunk = convert(chunk, (2, 2), &[0], &conversion);
        assert_eq!(chunk.data, [4, 4, 0, 255]);
        assert_eq!(chunk.nodata_mask, [true, false, false, false]);

        // In RGB, all bands must match.
        let chunk = DecodingResult::U16(vec![1000, 1000, 1000, 1000, 1000, 0]);
        let chunk = convert(chunk, (2, 1), &[0, 1, 2], &conversion);
        assert_eq!(chunk.nodata_mask, [true, false]);
    }

    #[test]
    fn nan_is_nodata() {
        let conversion = SampleConversion {
            nodata: None,
            range: range(0.0, 1.0),
        };
        let chunk = DecodingResult::F32(vec![0.0, f32::NAN, 1.0]);
        let chunk = convert(chunk, (3, 1), &[0], &conversion);
        assert_eq!(chunk.nodata_mask, [false, true, false]);
        assert_eq!((chunk.data[0], chunk.data[2]), (0, 255));
    }

    #[test]
    fn u8_is_not_scaled() {
        let conversion = SampleConversion {
            nodata: None,
            range: range(0.0, 10.0),
        };
        for (bands, expected) in [
            (&[0, 1, 2, 3, 4][..], &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10][..]),
            (&[0, 1, 2, 4], &[1, 2, 3, 5, 6, 7, 8, 10]),
            (&[0, 1, 2], &[1, 2, 3, 6, 7, 8]),
            (&[0, 3], &[1, 4, 6, 9]),
        ] {
            let chunk = DecodingResult::U8((1..=10).collect());
            let chunk = convert(chunk, (2, 1), bands, &conversion);
            assert_eq!((chunk.stride, &chunk.data[..]), (bands.len(), expected));
            assert!(chunk.nodata_mask.is_empty());
        }
    }

    #[test]
    fn alpha_is_scaled_separately() {
        let conversion = SampleConversion {
            nodata: None,
            range: range(0.0, 1000.0),
        };
        // The 4th band is neither a color nor alpha.
        let data = vec![0, 500, 1000, 7, 65535, 0, 0, 0, 7, 32768];
        let chunk = convert(
            DecodingResult::U16(data),
            (2, 1),
            &[0, 1, 2, 4],
            &conversion,
        );
        assert_eq!(chunk.data, [0, 128, 255, 255, 0, 0, 0, 128]);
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
        assert_eq!(value_range_of_samples(&data, 2, nodata), range(10.0, 20.0));
        // RGB has no alpha.
        let data = [3_i16, 4, 0];
        assert_eq!(value_range_of_samples(&data, 3, None), range(0.0, 4.0));
    }

    #[test]
    fn bands_are_chosen_by_extra_samples() {
        use ExtraSamples::{AssociatedAlpha, UnassociatedAlpha as Alpha, Unspecified as Other};
        use tiff::encoder::{TiffEncoder, colortype};

        // All bands except the first one are extra samples.
        for (extra_samples, expected) in [
            (&[Other][..], &[0][..]),
            (&[Alpha], &[0, 1]),
            (&[AssociatedAlpha], &[0, 1]),
            (&[Other, Other], &[0, 1, 2]),
            (&[Other, Alpha], &[0, 2]),
            (&[Other, Other, Other], &[0, 1, 2]),
            (&[Other, Other, Alpha], &[0, 1, 2, 3]),
            (&[Alpha, Other, Other], &[0, 2, 3, 1]),
            (&[Other, Other, Other, Alpha], &[0, 1, 2, 4]),
            (&[Other, Other, Alpha, Alpha], &[0, 1, 2, 3]),
            // 2 bands without the tag
            (&[], &[0]),
        ] {
            let mut file = std::io::Cursor::new(Vec::new());
            let mut encoder = TiffEncoder::new(&mut file).unwrap();
            let mut image = encoder.new_image::<colortype::Gray16>(1, 1).unwrap();
            if extra_samples.is_empty() {
                let tags = image.encoder();
                tags.write_tag(Tag::SamplesPerPixel, 2_u16).unwrap();
            } else {
                image.extra_samples(extra_samples).unwrap();
            }
            image.write_data(&vec![0; 1 + extra_samples.len()]).unwrap();
            file.set_position(0);
            let mut decoder = Decoder::new(file).unwrap();
            let color_type = decoder.colortype().unwrap();
            assert!(matches!(color_type, ColorType::Multiband { .. }));
            let bands = rendered_bands(&mut decoder).unwrap();
            assert_eq!(bands, expected, "{extra_samples:?}");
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
