use std::io::{Read, Seek};

use tiff::ColorType;
use tiff::decoder::{Decoder, DecodingResult, ifd};
use tiff::tags::Tag;

use super::cache::{ChunkKey, ChunkMap};

pub(super) const TAG_YCBCR_COEFFICIENTS: Tag = Tag::Unknown(529);

/// Minimal chunk layout extracted from a tiff::decoder::Decoder.
/// Replaces the tiff-compio ChunkLayout with only the fields this crate needs.
#[derive(Debug, Clone)]
pub(crate) struct ChunkLayout {
    pub image_width: u32,
    pub image_height: u32,
    pub chunk_width: u32,
    pub chunk_height: u32,
    pub chunks_across: u32,
    pub chunks_down: u32,
    pub chunk_count: u32,
}

impl ChunkLayout {
    /// Build a ChunkLayout by querying a tiff Decoder for dimensions and chunk sizes.
    pub(crate) fn from_decoder<R: Read + Seek>(
        decoder: &mut Decoder<R>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let (image_width, image_height) = decoder.dimensions()?;
        let (chunk_width, chunk_height) = decoder.chunk_dimensions();

        let chunks_across = image_width.div_ceil(chunk_width);
        let chunks_down = image_height.div_ceil(chunk_height);
        let chunk_count = chunks_across * chunks_down;

        Ok(Self {
            image_width,
            image_height,
            chunk_width,
            chunk_height,
            chunks_across,
            chunks_down,
            chunk_count,
        })
    }
}

/// Convert a `tiff::decoder::DecodingResult` to `Vec<u8>`.
///
/// For U8 data this is a passthrough. For wider/signed/float types, a two-pass
/// min/max normalization maps the actual data range to [0, 255].
pub(crate) fn normalize_decoding_result(result: DecodingResult) -> Vec<u8> {
    match result {
        DecodingResult::U8(v) => v,
        DecodingResult::U16(v) => normalize_slice(&v, |x| *x as f64),
        DecodingResult::U32(v) => normalize_slice(&v, |x| *x as f64),
        DecodingResult::U64(v) => normalize_slice(&v, |x| *x as f64),
        DecodingResult::I8(v) => normalize_slice(&v, |x| *x as f64),
        DecodingResult::I16(v) => normalize_slice(&v, |x| *x as f64),
        DecodingResult::I32(v) => normalize_slice(&v, |x| *x as f64),
        DecodingResult::I64(v) => normalize_slice(&v, |x| *x as f64),
        DecodingResult::F32(v) => normalize_slice(&v, |x| *x as f64),
        DecodingResult::F16(v) => normalize_slice(&v, |x| f64::from(f32::from(*x))),
        DecodingResult::F64(v) => normalize_slice(&v, |x| *x),
    }
}

/// Two-pass min/max normalization to [0, 255].
fn normalize_slice<T>(data: &[T], to_f64: impl Fn(&T) -> f64) -> Vec<u8> {
    if data.is_empty() {
        return Vec::new();
    }

    // Pass 1: find actual data range
    let mut min = f64::INFINITY;
    let mut max = f64::NEG_INFINITY;
    for v in data {
        let n = to_f64(v);
        if n.is_finite() {
            min = min.min(n);
            max = max.max(n);
        }
    }

    let range = if min.is_finite() && max.is_finite() {
        max - min
    } else {
        0.0
    };

    if range.abs() < f64::EPSILON {
        return vec![0; data.len()];
    }

    // Pass 2: normalize
    data.iter()
        .map(|v| {
            let t = ((to_f64(v) - min) / range).clamp(0.0, 1.0);
            (t * 255.0).round() as u8
        })
        .collect()
}

/// Return an error if the image is YCbCr of a kind that [`ycbcr_to_rgb()`] can't convert.
/// Images of other color types are always accepted.
pub(super) fn check_ycbcr_support<R: Read + Seek>(
    decoder: &mut Decoder<R>,
) -> Result<(), Box<dyn std::error::Error>> {
    let ColorType::YCbCr(bits) = decoder.colortype()? else {
        return Ok(());
    };
    if bits != 8 {
        return Err(format!("YCbCr with {bits} bits per sample").into());
    }

    // ITU-R BT.601, which is also the default when the tag is missing.
    const STANDARD: [f64; 3] = [0.299, 0.587, 0.114];
    let is_standard = |(value, standard): (&ifd::Value, f64)| {
        matches!(value, ifd::Value::Rational(n, d)
            if (f64::from(*n) / f64::from(*d) - standard).abs() < 1e-3)
    };
    match decoder.find_tag(TAG_YCBCR_COEFFICIENTS)? {
        None => Ok(()),
        Some(ifd::Value::List(values))
            if values.len() == STANDARD.len() && values.iter().zip(STANDARD).all(is_standard) =>
        {
            Ok(())
        }
        Some(value) => Err(format!("non-standard YCbCrCoefficients {value:?}").into()),
    }
}

/// Convert interleaved 8-bit YCbCr (ITU-R BT.601, full range) to RGB in place.
///
/// The `tiff` crate decompresses JPEG and upsamples the chroma, but leaves the color as is.
/// Uses the same 16-bit fixed-point arithmetic as libjpeg.
pub(super) fn ycbcr_to_rgb(data: &mut [u8]) {
    const HALF: i32 = 1 << 15;
    for px in data.as_chunks_mut::<3>().0 {
        let y = i32::from(px[0]);
        let cb = i32::from(px[1]) - 128;
        let cr = i32::from(px[2]) - 128;
        let r = y + ((91881 * cr + HALF) >> 16); // 1.402
        let g = y + ((-22554 * cb - 46802 * cr + HALF) >> 16); // 0.34414, 0.71414
        let b = y + ((116130 * cb + HALF) >> 16); // 1.772
        *px = [r, g, b].map(|v| v.clamp(0, 255) as u8);
    }
}

pub(super) struct SourceSampler {
    pub(super) reader: ChunkedTiffSampler,
}

/// Layout-only metadata for chunked TIFF sampling.
/// Does NOT hold a decoder — all I/O is done externally.
pub(super) struct ChunkedTiffSampler {
    pub(super) width: usize,
    pub(super) height: usize,
    pub(super) chunk_w: usize,
    pub(super) chunk_h: usize,
    pub(super) chunks_across: usize,
    pub(super) chunk_count: usize,
}

impl ChunkedTiffSampler {
    /// Build a sampler from pre-computed layout metadata (no file I/O).
    pub(super) fn from_layout(layout: &ChunkLayout) -> Result<Self, Box<dyn std::error::Error>> {
        let chunk_w = layout.chunk_width as usize;
        let chunk_h = layout.chunk_height as usize;
        if chunk_w == 0 || chunk_h == 0 {
            return Err("invalid chunk dimensions".into());
        }

        Ok(Self {
            width: layout.image_width as usize,
            height: layout.image_height as usize,
            chunk_w,
            chunk_h,
            chunks_across: layout.chunks_across as usize,
            chunk_count: layout.chunk_count as usize,
        })
    }

    pub(super) fn chunk_and_local(&self, xi: isize, yi: isize) -> Option<(u32, usize, usize)> {
        if xi < 0 || yi < 0 || xi >= self.width as isize || yi >= self.height as isize {
            return None;
        }
        let xi = xi as usize;
        let yi = yi as usize;
        let cx = xi / self.chunk_w;
        let cy = yi / self.chunk_h;
        let chunk_idx = (cy * self.chunks_across + cx) as u32;
        if chunk_idx as usize >= self.chunk_count {
            return None;
        }
        let x0 = cx * self.chunk_w;
        let y0 = cy * self.chunk_h;
        Some((chunk_idx, xi.saturating_sub(x0), yi.saturating_sub(y0)))
    }
}

/// Convert the samples of a pixel (gray or RGB, with or without alpha) to RGBA.
#[inline(always)]
pub(super) fn to_rgba(px: &[u8]) -> [u8; 4] {
    match *px {
        [] => [0; 4],
        [g] => [g, g, g, 255],
        [g, a] => [g, g, g, a],
        [r, g, b] => [r, g, b, 255],
        [r, g, b, a, ..] => [r, g, b, a],
    }
}

/// Consecutive pixels of a row that lie in the same chunk.
pub(super) struct RowSegment<'a> {
    /// Position of the first pixel in the source.
    pub(super) x: isize,
    pub(super) y: isize,
    /// Samples per pixel.
    pub(super) stride: usize,
    /// Samples of all pixels.
    pub(super) data: &'a [u8],
}

impl SourceSampler {
    /// Sample a pixel using pre-loaded chunk data from the batch map.
    pub(super) fn sample_pixel_opt(
        &self,
        source_idx: usize,
        xi: isize,
        yi: isize,
        chunk_map: &ChunkMap,
    ) -> Option<[u8; 4]> {
        let (chunk_idx, lx, ly) = self.reader.chunk_and_local(xi, yi)?;
        let chunk = chunk_map.get(&ChunkKey {
            source_idx,
            chunk_idx,
        })?;
        let px = chunk.row(lx, ly, 1);
        (!px.is_empty()).then(|| to_rgba(px))
    }

    /// Call `f` for the pixels in a box, whose bounds are inclusive, one row of one chunk at a
    /// time. Each chunk is looked up only once.
    ///
    /// Out-of-bounds pixels and pixels of chunks missing from `chunk_map` are skipped.
    #[inline(always)]
    pub(super) fn for_each_row_segment<'a>(
        &self,
        source_idx: usize,
        (x_min, x_max): (isize, isize),
        (y_min, y_max): (isize, isize),
        chunk_map: &'a ChunkMap,
        mut f: impl FnMut(RowSegment<'a>),
    ) {
        let r = &self.reader;
        let (x_min, y_min) = (x_min.max(0), y_min.max(0));
        let x_max = x_max.min(r.width as isize - 1);
        let y_max = y_max.min(r.height as isize - 1);

        let mut y = y_min;
        while y <= y_max {
            let mut x = x_min;
            let mut next_y = y_max + 1;
            while x <= x_max {
                let Some((chunk_idx, lx, ly)) = r.chunk_and_local(x, y) else {
                    break;
                };
                let next_x = (x + (r.chunk_w - lx) as isize).min(x_max + 1);
                next_y = (y + (r.chunk_h - ly) as isize).min(y_max + 1);
                let key = ChunkKey {
                    source_idx,
                    chunk_idx,
                };
                if let Some(chunk) = chunk_map.get(&key) {
                    for (row, y) in (ly..).zip(y..next_y) {
                        let data = chunk.row(lx, row, (next_x - x) as usize);
                        if !data.is_empty() {
                            f(RowSegment {
                                x,
                                y,
                                stride: chunk.stride,
                                data,
                            });
                        }
                    }
                }
                x = next_x;
            }
            y = next_y;
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::convert::cache::ChunkData;

    /// One 5x4 source split into 2x2 chunks, with the first `stride` samples of each pixel.
    pub(in crate::convert) fn source_from_pixels<const N: usize>(
        stride: usize,
        pixel: impl Fn(usize, usize) -> [u8; N],
    ) -> (Vec<SourceSampler>, ChunkMap) {
        let (width, height, chunk) = (5usize, 4usize, 2usize);
        let chunks_across = width.div_ceil(chunk);
        let chunks_down = height.div_ceil(chunk);
        let mut chunk_map = ChunkMap::default();
        for cy in 0..chunks_down {
            for cx in 0..chunks_across {
                let cw = chunk.min(width - cx * chunk);
                let ch = chunk.min(height - cy * chunk);
                let mut data = Vec::new();
                for ly in 0..ch {
                    for lx in 0..cw {
                        let (x, y) = (cx * chunk + lx, cy * chunk + ly);
                        data.extend_from_slice(&pixel(x, y)[..stride]);
                    }
                }
                let key = ChunkKey {
                    source_idx: 0,
                    chunk_idx: (cy * chunks_across + cx) as u32,
                };
                let chunk = ChunkData {
                    width: cw,
                    stride,
                    data,
                };
                chunk_map.extend([(key, chunk)]);
            }
        }
        let reader = ChunkedTiffSampler {
            width,
            height,
            chunk_w: chunk,
            chunk_h: chunk,
            chunks_across,
            chunk_count: chunks_across * chunks_down,
        };
        (vec![SourceSampler { reader }], chunk_map)
    }

    /// A gray source whose pixels are `10 * y + x`.
    fn sampler() -> (SourceSampler, ChunkMap) {
        let (mut samplers, chunk_map) = source_from_pixels(1, |x, y| [(10 * y + x) as u8]);
        (samplers.remove(0), chunk_map)
    }

    fn pixels_in_box(
        (sampler, chunk_map): &(SourceSampler, ChunkMap),
        x_range: (isize, isize),
        y_range: (isize, isize),
    ) -> Vec<u8> {
        let mut pixels = Vec::new();
        sampler.for_each_row_segment(0, x_range, y_range, chunk_map, |segment| {
            assert_eq!(
                isize::from(segment.data[0]),
                10 * segment.y + segment.x,
                "the position is wrong"
            );
            pixels.extend_from_slice(segment.data);
        });
        pixels.sort_unstable();
        pixels
    }

    #[test]
    fn row_segments_cover_each_pixel_of_the_box_once() {
        let source = sampler();
        for (x_min, x_max) in (-2..7).flat_map(|min| (min..7).map(move |max| (min, max))) {
            for (y_min, y_max) in (-2..6).flat_map(|min| (min..6).map(move |max| (min, max))) {
                let expected: Vec<u8> = (0..4_u8)
                    .flat_map(|y| (0..5_u8).map(move |x| (x, y)))
                    .filter(|&(x, y)| {
                        (x_min..=x_max).contains(&x.into()) && (y_min..=y_max).contains(&y.into())
                    })
                    .map(|(x, y)| 10 * y + x)
                    .collect();
                let pixels = pixels_in_box(&source, (x_min, x_max), (y_min, y_max));
                assert_eq!(pixels, expected, "{x_min}..={x_max}, {y_min}..={y_max}");
            }
        }
    }

    #[test]
    fn missing_pixels_are_skipped() {
        let (sampler, mut chunk_map) = sampler();
        // Without the chunk in the middle of the upper row
        chunk_map.retain(|key| key.chunk_idx != 1);
        // Too short, as for images with less than a byte per sample
        let key = ChunkKey {
            source_idx: 0,
            chunk_idx: 0,
        };
        let short = ChunkData {
            width: 2,
            stride: 1,
            data: vec![0],
        };
        chunk_map.extend([(key, short)]);

        assert_eq!(sampler.sample_pixel_opt(0, 2, 0, &chunk_map), None);
        assert_eq!(sampler.sample_pixel_opt(0, 1, 0, &chunk_map), None);
        assert_eq!(
            sampler.sample_pixel_opt(0, 4, 1, &chunk_map),
            Some([14, 14, 14, 255])
        );
        let pixels = pixels_in_box(&(sampler, chunk_map), (0, 4), (0, 2));
        assert_eq!(pixels, [0, 4, 14, 20, 21, 22, 23, 24]);
    }
}
