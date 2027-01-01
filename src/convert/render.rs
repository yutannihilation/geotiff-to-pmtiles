use crate::cli::Resampling;
use crate::resample::TileMapping;

use super::TILE_SIZE;
use super::cache::{ChunkMap, PixelRow, to_rgba};
use super::source::{RowSegment, SourceSampler};

/// Per-source sampling position for the current output row, advanced by one
/// output pixel at a time. The mapping is piecewise bilinear, so the steps are
/// constant (column step) or linear (row step) only inside one grid cell;
/// `next_switch` is the pixel index at which the cursor must be re-seeded from
/// the next cell.
#[derive(Clone, Copy, Default)]
struct RowSampleCursor {
    source_idx: usize,
    x: f64,
    y: f64,
    /// Source-space step to the next output column.
    dx: f64,
    dy: f64,
    /// Source-space step to the next output row, at the current column.
    /// Together with `dx`/`dy` it spans the output pixel's footprint (used by `Average`).
    row_dx: f64,
    row_dy: f64,
    /// Per-column change of `row_dx`/`row_dy`.
    row_ddx: f64,
    row_ddy: f64,
    next_switch: usize,
}

pub(super) fn render_tile_chunked(
    sources: &[SourceSampler],
    selected: &[(usize, TileMapping)],
    resampling: Resampling,
    chunk_map: &ChunkMap,
    out: &mut Vec<u8>,
) {
    out.clear();
    out.resize(TILE_SIZE * TILE_SIZE * 4, 0);
    // Match once per tile so each method gets its own monomorphized pixel loop.
    match resampling {
        Resampling::Nearest => fill_tile(out, selected, |cursors| {
            first_valid(cursors, |c| {
                sample_nearest_opt(sources, c.source_idx, c.x, c.y, chunk_map)
            })
        }),
        Resampling::Bilinear => fill_tile(out, selected, |cursors| {
            first_valid(cursors, |c| {
                sample_bilinear_opt(sources, c.source_idx, c.x, c.y, chunk_map)
            })
        }),
        Resampling::Average => fill_tile(out, selected, |cursors| {
            sample_average_multi(sources, cursors, chunk_map)
        }),
    }
}

/// Multi-source policy for point samplers: the first source in input order that yields a
/// valid sample wins; transparent if none does.
fn first_valid(
    cursors: &[RowSampleCursor],
    sample: impl FnMut(&RowSampleCursor) -> Option<[u8; 4]>,
) -> [u8; 4] {
    cursors.iter().find_map(sample).unwrap_or_default()
}

/// Position of the center of output pixel `i` along an axis of the tile, where 0 and 1 are the
/// edges of the tile.
pub(super) fn pixel_center(i: usize) -> f64 {
    (i as f64 + 0.5) / TILE_SIZE as f64
}

/// Source pixels to load beyond the raster-space bbox of a tile's `mapping` so that every
/// pixel `resampling` reads lies in a loaded chunk.
pub(super) fn source_margin(resampling: Resampling, mapping: &TileMapping) -> (f64, f64) {
    match resampling {
        // Bilinear reads one neighbor beyond the sample point.
        Resampling::Nearest | Resampling::Bilinear => (1.0, 1.0),
        // Average reads each output pixel's footprint, whose half-extent is
        // 0.5 * (|column step| + |row step|). Inside a grid cell both steps are
        // interpolated between the cell's edges, so the longest cell edge bounds them.
        // The 1.0 covers the half pixel the footprint's edge pixels extend beyond it and
        // the minimum half-extent of 0.5.
        Resampling::Average => {
            let (mut col_x, mut col_y, mut row_x, mut row_y) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
            for [ul, ur, ll, lr] in mapping.usable_cells() {
                for (p, q) in [(ul, ur), (ll, lr)] {
                    col_x = col_x.max((q.x - p.x).abs());
                    col_y = col_y.max((q.y - p.y).abs());
                }
                for (p, q) in [(ul, ll), (ur, lr)] {
                    row_x = row_x.max((q.x - p.x).abs());
                    row_y = row_y.max((q.y - p.y).abs());
                }
            }
            // One output pixel is cells / TILE_SIZE of a cell edge.
            let half_step = 0.5 * mapping.cells() as f64 / TILE_SIZE as f64;
            (
                1.0 + (col_x + row_x) * half_step,
                1.0 + (col_y + row_y) * half_step,
            )
        }
    }
}

fn fill_tile(
    out: &mut [u8],
    selected: &[(usize, TileMapping)],
    mut sample: impl FnMut(&[RowSampleCursor]) -> [u8; 4],
) {
    // Render one TILE_SIZE x TILE_SIZE output tile in scanline order.
    let mut cursors = Vec::with_capacity(selected.len());
    for (j, row) in out
        .as_chunks_mut::<{ TILE_SIZE * 4 }>()
        .0
        .iter_mut()
        .enumerate()
    {
        let v = pixel_center(j);
        refill_row_cursors(&mut cursors, selected, v);
        render_row(&mut cursors, selected, v, row, &mut sample);
    }
}

/// Render one output row. The row is processed in segments between cell
/// switches of any source's cursor, so the inner loop is a plain additive step.
fn render_row<F>(
    cursors: &mut [RowSampleCursor],
    selected: &[(usize, TileMapping)],
    v: f64,
    row: &mut [u8],
    mut sample: F,
) where
    F: FnMut(&[RowSampleCursor]) -> [u8; 4],
{
    let mut i = 0;
    while i < TILE_SIZE {
        let seg_end = cursors
            .iter()
            .map(|c| c.next_switch)
            .min()
            .unwrap_or(TILE_SIZE)
            .min(TILE_SIZE);
        for i in i..seg_end {
            let px = sample(cursors);
            row[i * 4..i * 4 + 4].copy_from_slice(&px);
            advance_cursors(cursors);
        }
        i = seg_end;
        if i < TILE_SIZE {
            for (c, (_, mapping)) in cursors.iter_mut().zip(selected) {
                if i >= c.next_switch {
                    *c = seed_cursor(c.source_idx, mapping, v, i);
                }
            }
        }
    }
}

fn refill_row_cursors(
    cursors: &mut Vec<RowSampleCursor>,
    selected: &[(usize, TileMapping)],
    v: f64,
) {
    // Seed one cursor per source at the first pixel of the row.
    cursors.clear();
    for (source_idx, mapping) in selected {
        cursors.push(seed_cursor(*source_idx, mapping, v, 0));
    }
}

/// Position for grid cells that have no source position. All samplers yield no sample
/// there because it is beside any raster.
const OUTSIDE_RASTER: f64 = -1e9;

/// Cursor positioned exactly at output pixel `i` of the row at UV `v`, with the
/// per-pixel steps for the grid cell containing that pixel.
fn seed_cursor(source_idx: usize, mapping: &TileMapping, v: f64, i: usize) -> RowSampleCursor {
    let n = mapping.cells() as f64;
    let size = TILE_SIZE as f64;
    let u = pixel_center(i);
    let cu = mapping.cell_index(u);
    let cv = mapping.cell_index(v);
    // First pixel whose center lies in the next cell; the last cell runs to the row end.
    let next_switch = if cu + 1 == mapping.cells() {
        TILE_SIZE
    } else {
        (((cu + 1) as f64 * size / n - 0.5).ceil() as usize).max(i + 1)
    };
    if !mapping.is_usable(cu, cv) {
        return RowSampleCursor {
            source_idx,
            x: OUTSIDE_RASTER,
            y: OUTSIDE_RASTER,
            next_switch,
            ..Default::default()
        };
    }
    let (left, right) = mapping.row_segment(v, cu);
    let lu = u * n - cu as f64;
    // One output pixel advances u (or v) by 1/size, i.e. n/size of the cell width.
    let step = n / size;
    // The cell is bilinear, so the per-row step is the cell's left edge vector at lu = 0 and
    // its right edge vector at lu = 1: constant down the cell, linear along the row.
    let [ul, ur, ll, lr] = mapping.corners(cu, cv);
    let (left_row_x, left_row_y) = ((ll.x - ul.x) * step, (ll.y - ul.y) * step);
    let (right_row_x, right_row_y) = ((lr.x - ur.x) * step, (lr.y - ur.y) * step);
    RowSampleCursor {
        source_idx,
        x: left.x + (right.x - left.x) * lu,
        y: left.y + (right.y - left.y) * lu,
        dx: (right.x - left.x) * step,
        dy: (right.y - left.y) * step,
        row_dx: left_row_x + (right_row_x - left_row_x) * lu,
        row_dy: left_row_y + (right_row_y - left_row_y) * lu,
        row_ddx: (right_row_x - left_row_x) * step,
        row_ddy: (right_row_y - left_row_y) * step,
        next_switch,
    }
}

fn advance_cursors(cursors: &mut [RowSampleCursor]) {
    // Hot-path update used once per output pixel inside a grid cell.
    for c in cursors {
        c.x += c.dx;
        c.y += c.dy;
        c.row_dx += c.row_ddx;
        c.row_dy += c.row_ddy;
    }
}

/// `x.floor()`. The functions of `f64` are slow on x86-64, because rounding instructions are not
/// available on all CPUs.
#[inline(always)]
fn floor(x: f64) -> isize {
    let truncated = x as isize;
    truncated.saturating_sub(isize::from(truncated as f64 > x))
}

/// `x.ceil()`, see [`floor`].
#[inline(always)]
fn ceil(x: f64) -> isize {
    let truncated = x as isize;
    truncated.saturating_add(isize::from((truncated as f64) < x))
}

/// Round a color, which can't be negative.
#[inline(always)]
fn round_to_u8(x: f64) -> u8 {
    (x + 0.5) as u8
}

/// Smallest footprint half-extent, in source pixels. A box one source pixel wide centered on
/// the sample point overlaps its two neighbors by exactly the bilinear weights, so `Average`
/// equals bilinear interpolation when upsampling instead of degenerating to nearest.
const MIN_FOOTPRINT_HALF_EXTENT: f64 = 0.5;

/// Length of the overlap of `[lo, hi]` with source pixel `k`, which covers `[k - 0.5, k + 0.5]`
/// (pixel centers are at integer coordinates, matching `nearest` and `bilinear`).
fn pixel_overlap(lo: f64, hi: f64, k: isize) -> f64 {
    let k = k as f64;
    (hi.min(k + 0.5) - lo.max(k - 0.5)).max(0.0)
}

/// Footprint coverage left below this is treated as fully covered.
const COVERAGE_EPSILON: f64 = 1e-9;

/// Weighted sums of one footprint over valid source pixels, with premultiplied alpha.
#[derive(Default)]
struct AverageAccum {
    rgb: [f64; 3],
    a: f64,
    /// Total overlap area of the valid (in-bounds, non-nodata) pixels.
    w: f64,
}

impl AverageAccum {
    #[inline(always)]
    fn add_pixel(&mut self, rgba: [u8; 4], w: f64) {
        let alpha = f64::from(rgba[3]) * w;
        for ch in 0..3 {
            self.rgb[ch] += f64::from(rgba[ch]) * alpha;
        }
        self.a += alpha;
        self.w += w;
    }

    /// Add pixels that all have the weight `w`.
    #[inline(always)]
    fn add(&mut self, pixels: PixelRow, w: f64) {
        // A constant stride makes the loop much faster.
        match pixels.stride {
            1 => self.add_pixels::<1>(pixels, w),
            2 => self.add_pixels::<2>(pixels, w),
            3 => self.add_pixels::<3>(pixels, w),
            4 => self.add_pixels::<4>(pixels, w),
            _ => {
                for (_, px) in pixels.valid_pixels() {
                    self.add_pixel(px, w);
                }
            }
        }
    }

    /// `N` is the stride of `pixels`.
    #[inline(always)]
    fn add_pixels<const N: usize>(&mut self, mut pixels: PixelRow, w: f64) {
        while !pixels.is_empty() {
            // The sums of so many pixels fit in u32: 255 * 255 * 2^16 < 2^32.
            let (head, rest) = pixels.split_at(1 << 16);
            pixels = rest;
            let data = head.data.as_chunks::<N>().0.iter();
            let (rgb, a, count) = if head.nodata_mask.is_empty() {
                sum_pixels(data.map(|px| (px, true)))
            } else {
                sum_pixels(data.zip(head.nodata_mask).map(|(px, nodata)| (px, !nodata)))
            };
            for ch in 0..3 {
                self.rgb[ch] += f64::from(rgb[ch]) * w;
            }
            self.a += f64::from(a) * w;
            self.w += f64::from(count) * w;
        }
    }
}

/// Sums of RGB with premultiplied alpha and of alpha, and the number of pixels. Each pixel comes
/// with whether it is valid.
#[inline(always)]
fn sum_pixels<'a, const N: usize>(
    pixels: impl Iterator<Item = (&'a [u8; N], bool)>,
) -> ([u32; 3], u32, u32) {
    let (mut rgb, mut a, mut count) = ([0_u32; 3], 0_u32, 0_u32);
    for (px, is_valid) in pixels {
        // Without a branch, so that the loop can be vectorized.
        let is_valid = u32::from(is_valid);
        let px = to_rgba(px);
        let alpha = u32::from(px[3]) * is_valid;
        for ch in 0..3 {
            rgb[ch] += u32::from(px[ch]) * alpha;
        }
        a += alpha;
        count += is_valid;
    }
    (rgb, a, count)
}

fn sample_average_multi(
    samplers: &[SourceSampler],
    cursors: &[RowSampleCursor],
    chunk_map: &ChunkMap,
) -> [u8; 4] {
    // Fill the footprint from the sources in input order. Each source contributes the
    // fraction of the footprint it covers, limited to what earlier sources left uncovered:
    // adjacent sources are blended across their seam, overlapping ones keep input-order
    // priority. A single source reduces to its own average (scale exactly 1).
    let mut total = AverageAccum::default();
    let mut remaining = 1.0_f64;
    // Sums are in each source's own pixel-area units; rescale them to the first contributing
    // source's units so sources of different resolution or CRS mix by coverage, not pixel count.
    let mut ref_area = None;
    for c in cursors {
        let (acc, area) = accumulate_average(&samplers[c.source_idx], c, chunk_map);
        if acc.w <= 0.0 {
            continue;
        }
        let ref_area = *ref_area.get_or_insert(area);
        let coverage = (acc.w / area).min(1.0);
        let take = coverage.min(remaining);
        // Contributes total weight `take * ref_area`; exactly 1 for a single source.
        let scale = (take / coverage) * (ref_area / area);
        for ch in 0..3 {
            total.rgb[ch] += acc.rgb[ch] * scale;
        }
        total.a += acc.a * scale;
        total.w += acc.w * scale;
        remaining -= take;
        if remaining <= COVERAGE_EPSILON {
            break;
        }
    }

    if total.w <= 0.0 || total.a <= 0.0 {
        // No valid pixel, or only fully transparent ones.
        return [0, 0, 0, 0];
    }
    let mut out = [0_u8; 4];
    for ch in 0..3 {
        out[ch] = round_to_u8(total.rgb[ch] / total.a);
    }
    out[3] = round_to_u8(total.a / total.w);
    out
}

/// Accumulate one source's valid pixels over the cursor's footprint.
/// Returns the sums and the footprint area (both in that source's pixel units).
fn accumulate_average(
    sampler: &SourceSampler,
    c: &RowSampleCursor,
    chunk_map: &ChunkMap,
) -> (AverageAccum, f64) {
    // The output pixel's footprint in source space is the parallelogram spanned by the
    // column step (dx, dy) and the row step (row_dx, row_dy). Approximate it by its
    // axis-aligned bounding box, at least one source pixel wide, and weight each source
    // pixel by its overlap area.
    let hx = (0.5 * (c.dx.abs() + c.row_dx.abs())).max(MIN_FOOTPRINT_HALF_EXTENT);
    let hy = (0.5 * (c.dy.abs() + c.row_dy.abs())).max(MIN_FOOTPRINT_HALF_EXTENT);
    let area = 4.0 * hx * hy;
    let (x_lo, x_hi) = (c.x - hx, c.x + hx);
    let (y_lo, y_hi) = (c.y - hy, c.y + hy);
    let (kx_min, kx_max) = (floor(x_lo + 0.5), ceil(x_hi + 0.5) - 1);
    let (ky_min, ky_max) = (floor(y_lo + 0.5), ceil(y_hi + 0.5) - 1);
    // Interior columns are fully covered (weight exactly 1); only the edge columns are partial.
    let wx_first = pixel_overlap(x_lo, x_hi, kx_min);
    let wx_last = pixel_overlap(x_lo, x_hi, kx_max);

    // Only the part inside the image is visited, so footprints far larger than the raster
    // (very low zooms) or beside it cost no more than the pixels actually read.
    // Weights still use the whole box.
    let mut acc = AverageAccum::default();
    sampler.for_each_row_segment(
        c.source_idx,
        (kx_min, kx_max),
        (ky_min, ky_max),
        chunk_map,
        |RowSegment { x, y, pixels }| {
            let wy = pixel_overlap(y_lo, y_hi, y);
            // Split off the edge columns if they are in this segment.
            let (pixels, last) = pixels.split_at((kx_max - x) as usize);
            let (first, interior) = pixels.split_at(usize::from(x == kx_min));
            for (_, px) in first.valid_pixels() {
                acc.add_pixel(px, wx_first * wy);
            }
            acc.add(interior, wy);
            for (_, px) in last.valid_pixels() {
                acc.add_pixel(px, wx_last * wy);
            }
        },
    );
    (acc, area)
}

/// Index of the source pixel containing `t`, along an axis of `len` pixels. Pixel `k` covers
/// `[k - 0.5, k + 0.5)`, but the last pixel includes its end, so that output pixels exactly on
/// any edge of the raster are not transparent. The tolerance is for rounding errors.
fn nearest_pixel(t: f64, len: usize) -> isize {
    const TOLERANCE: f64 = 1e-6;
    let end = len as f64 - 0.5;
    if (t - end).abs() <= TOLERANCE {
        return len as isize - 1;
    }
    floor(t + 0.5 + TOLERANCE)
}

fn sample_nearest_opt(
    samplers: &[SourceSampler],
    source_idx: usize,
    x: f64,
    y: f64,
    chunk_map: &ChunkMap,
) -> Option<[u8; 4]> {
    let reader = &samplers[source_idx].reader;
    let xi = nearest_pixel(x, reader.width);
    let yi = nearest_pixel(y, reader.height);
    samplers[source_idx].sample_pixel_opt(source_idx, xi, yi, chunk_map)
}

fn sample_bilinear_opt(
    samplers: &[SourceSampler],
    source_idx: usize,
    x: f64,
    y: f64,
    chunk_map: &ChunkMap,
) -> Option<[u8; 4]> {
    let (x0, y0) = (floor(x), floor(y));
    let (tx, ty) = (x - x0 as f64, y - y0 as f64);

    // Weighted 2x2 neighborhood around (x, y); invalid/nodata neighbors are skipped.
    let mut acc = [0.0_f64; 4];
    let mut wsum = 0.0_f64;
    samplers[source_idx].for_each_row_segment(
        source_idx,
        (x0, x0.saturating_add(1)),
        (y0, y0.saturating_add(1)),
        chunk_map,
        |segment| {
            let wy = if segment.y == y0 { 1.0 - ty } else { ty };
            for (i, px) in segment.pixels.valid_pixels() {
                let x = segment.x + i as isize;
                let w = if x == x0 { 1.0 - tx } else { tx } * wy;
                wsum += w;
                for c in 0..4 {
                    acc[c] += f64::from(px[c]) * w;
                }
            }
        },
    );

    if wsum <= f64::EPSILON {
        return None;
    }

    let mut out = [0_u8; 4];
    for c in 0..4 {
        out[c] = round_to_u8(acc[c] / wsum);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::source::tests::source_from_pixels;
    use crate::resample::Pt;

    #[test]
    fn render_row_cursors_match_mapping_eval_for_every_pixel() {
        // Two sources with different cell counts: a curved one (refines) and an affine one (1 cell).
        let curved = |u: f64, v: f64| Pt {
            x: 100.0 + 512.0 * u + 30.0 * u * u - 5.0 * v,
            y: 7.0 + 512.0 * v + 40.0 * v * v + 3.0 * u,
        };
        let affine = |u: f64, v: f64| Pt {
            x: 1000.0 + 256.0 * u,
            y: 2000.0 + 256.0 * v,
        };
        let selected = vec![
            (
                3usize,
                TileMapping::refine(0.125, TILE_SIZE, |u, v| Ok(curved(u, v))).unwrap(),
            ),
            (
                7usize,
                TileMapping::refine(0.125, TILE_SIZE, |u, v| Ok(affine(u, v))).unwrap(),
            ),
        ];
        assert!(selected[0].1.cells() > 1);
        assert_eq!(selected[1].1.cells(), 1);

        for j in [0usize, 1, 200, TILE_SIZE - 1] {
            let v = pixel_center(j);
            let mut cursors = Vec::new();
            refill_row_cursors(&mut cursors, &selected, v);
            let mut row = vec![0u8; TILE_SIZE * 4];
            let mut seen = Vec::new();
            render_row(&mut cursors, &selected, v, &mut row, |cursors| {
                seen.push(cursors.to_vec());
                [1, 2, 3, 4]
            });

            assert_eq!(seen.len(), TILE_SIZE);
            assert_eq!(row, [1u8, 2, 3, 4].repeat(TILE_SIZE));
            for (i, cursors) in seen.iter().enumerate() {
                let u = pixel_center(i);
                for (c, (source_idx, mapping)) in cursors.iter().zip(&selected) {
                    assert_eq!(c.source_idx, *source_idx);
                    let want = mapping.eval(u, v);
                    assert!(
                        (c.x - want.x).abs() < 1e-6 && (c.y - want.y).abs() < 1e-6,
                        "row {j} px {i} source {source_idx}: cursor ({}, {}) vs eval ({}, {})",
                        c.x,
                        c.y,
                        want.x,
                        want.y
                    );
                    // The row step is the mapping's change over one output row. Sample it a
                    // fraction of a row away so both points stay in the same grid cell.
                    let frac = 1e-3;
                    let below = mapping.eval(u, v + frac / TILE_SIZE as f64);
                    let (want_dx, want_dy) = ((below.x - want.x) / frac, (below.y - want.y) / frac);
                    assert!(
                        (c.row_dx - want_dx).abs() < 1e-6 && (c.row_dy - want_dy).abs() < 1e-6,
                        "row {j} px {i} source {source_idx}: row step ({}, {}) vs eval ({want_dx}, {want_dy})",
                        c.row_dx,
                        c.row_dy,
                    );
                }
            }
        }
    }

    #[test]
    fn unusable_cells_are_transparent() {
        // One output pixel per source pixel. The upper-left quarter can't be projected.
        let size = TILE_SIZE as f64;
        let mapping = TileMapping::refine(0.125, TILE_SIZE, |u, v| {
            if u < 0.5 && v < 0.5 {
                return Err("out of projection domain".into());
            }
            Ok(Pt {
                x: size * u - 0.5 - 254.0,
                y: size * v - 0.5 - 254.0,
            })
        })
        .unwrap();
        let (margin_x, margin_y) = source_margin(Resampling::Average, &mapping);
        assert!((margin_x - 1.5).abs() < 1e-9 && (margin_y - 1.5).abs() < 1e-9);

        let selected = vec![(0usize, mapping)];
        for resampling in [
            Resampling::Nearest,
            Resampling::Bilinear,
            Resampling::Average,
        ] {
            let (samplers, chunk_map) = test_source();
            let mut out = Vec::new();
            render_tile_chunked(&samplers, &selected, resampling, &chunk_map, &mut out);
            for (idx, px) in out.as_chunks::<4>().0.iter().enumerate() {
                let (i, j) = (idx % TILE_SIZE, idx / TILE_SIZE);
                // Without the unusable quarter, which ends at 255, the 5x4 px raster would
                // cover this range.
                if (254..=258).contains(&i) && (254..=257).contains(&j) {
                    let expected = if i <= 255 && j <= 255 { 0 } else { 255 };
                    assert_eq!(px[3], expected, "{resampling:?} at ({i}, {j})");
                }
            }
        }
    }

    #[test]
    fn output_pixels_are_sampled_at_their_centers() {
        // One output pixel per source pixel, with the 5x4 px raster in two opposite corners of
        // the tile. Each output pixel must be a copy of a source pixel.
        let size = TILE_SIZE as f64;
        for (left, top) in [(0, 0), (TILE_SIZE - 5, TILE_SIZE - 4)] {
            let mapping = TileMapping::refine(0.125, TILE_SIZE, |u, v| {
                // Integers are the centers of source pixels.
                Ok(Pt {
                    x: size * u - 0.5 - left as f64,
                    y: size * v - 0.5 - top as f64,
                })
            })
            .unwrap();
            let selected = vec![(0usize, mapping)];
            for resampling in [
                Resampling::Nearest,
                Resampling::Bilinear,
                Resampling::Average,
            ] {
                let (samplers, chunk_map) = test_source();
                let mut out = Vec::new();
                render_tile_chunked(&samplers, &selected, resampling, &chunk_map, &mut out);
                for (idx, px) in out.as_chunks::<4>().0.iter().enumerate() {
                    let (i, j) = (idx % TILE_SIZE, idx / TILE_SIZE);
                    let expected = if (left..left + 5).contains(&i) && (top..top + 4).contains(&j) {
                        test_pixel(i - left, j - top)
                    } else {
                        [0; 4]
                    };
                    assert_eq!(*px, expected, "{resampling:?} at ({i}, {j})");
                }
            }
        }
    }

    #[test]
    fn average_margin_covers_every_footprint() {
        // Strongly non-uniform mapping (like Web Mercator -> geographic at low zoom): the
        // step near the bottom of the tile is far larger than the bbox-wide mean step.
        let exact = |u: f64, v: f64| Pt {
            x: 4000.0 * u + 20.0 * v,
            y: 50.0 * (4.0 * v).exp() + 10.0 * u,
        };
        let mapping = TileMapping::refine(0.125, TILE_SIZE, |u, v| Ok(exact(u, v))).unwrap();
        assert!(mapping.cells() > 1);
        let (margin_x, margin_y) = source_margin(Resampling::Average, &mapping);
        let crate::resample::Bounds {
            min_x,
            min_y,
            max_x,
            max_y,
        } = mapping.bbox();
        let selected = vec![(0usize, mapping)];

        let mut worst_y = 0.0_f64;
        for j in 0..TILE_SIZE {
            let v = pixel_center(j);
            let mut cursors = Vec::new();
            refill_row_cursors(&mut cursors, &selected, v);
            let mut row = vec![0u8; TILE_SIZE * 4];
            render_row(&mut cursors, &selected, v, &mut row, |cursors| {
                let c = &cursors[0];
                let hx = 0.5 * (c.dx.abs() + c.row_dx.abs());
                let hy = 0.5 * (c.dy.abs() + c.row_dy.abs());
                worst_y = worst_y.max(hy);
                // Footprint plus the half pixel its edge pixels extend beyond it.
                assert!(c.x - hx - 0.5 >= min_x - margin_x && c.x + hx + 0.5 <= max_x + margin_x);
                assert!(c.y - hy - 0.5 >= min_y - margin_y && c.y + hy + 0.5 <= max_y + margin_y);
                [0, 0, 0, 0]
            });
        }
        // The mean-step bound (bbox / TILE_SIZE) is too small for this mapping.
        assert!(worst_y > (max_y - min_y) / TILE_SIZE as f64);
    }

    /// Color of a pixel of [`test_source`]
    fn test_pixel(x: usize, y: usize) -> [u8; 4] {
        [x * 50, y * 60 + 7, (x * 37 + y * 91) % 256, 255].map(|v| v as u8)
    }

    /// One 5x4 RGBA source split into 2x2 chunks, with a distinct value per pixel and channel.
    fn test_source() -> (Vec<SourceSampler>, ChunkMap) {
        source_from_pixels(4, test_pixel, &[])
    }

    #[test]
    fn floor_ceil_and_round_match_std() {
        for i in -40..=40 {
            for eps in [-1e-12, 0.0, 1e-12] {
                let x = f64::from(i) / 8.0 + eps;
                assert_eq!(floor(x), x.floor() as isize, "{x}");
                assert_eq!(ceil(x), x.ceil() as isize, "{x}");
                let color = x.abs() * 60.0;
                let expected = color.round().clamp(0.0, 255.0) as u8;
                assert_eq!(round_to_u8(color), expected, "{color}");
            }
        }
        assert_eq!(floor(OUTSIDE_RASTER), OUTSIDE_RASTER as isize);
    }

    #[test]
    fn average_matches_a_sum_over_single_pixels() {
        // Any number of samples per pixel, including alpha and ignored ones
        for (stride, nodata) in (1..=5)
            .flat_map(|stride| [&[][..], &[(2, 1), (3, 1), (0, 3)]].map(|nodata| (stride, nodata)))
        {
            let pixel = |x, y| {
                [x * 50, y * 80, (x * 37 + y * 91) % 256, x * 30 + y * 40, 99].map(|v| v as u8)
            };
            let (samplers, chunk_map) = source_from_pixels(stride, pixel, nodata);
            for step in [0.4, 1.0, 1.7, 3.2, 20.0] {
                for (x, y) in [(0.0, 0.0), (1.5, 1.5), (2.2, 1.9), (-0.4, 3.3), (4.6, 0.7)] {
                    let half = f64::max(0.5 * step, 0.5);
                    let (mut sums, mut total) = ([0.0; 4], 0.0);
                    for (ky, kx) in (0..4).flat_map(|ky| (0..5).map(move |kx| (ky, kx))) {
                        if nodata.contains(&(kx, ky)) {
                            continue;
                        }
                        let px = to_rgba(&pixel(kx, ky)[..stride]);
                        let w = pixel_overlap(x - half, x + half, kx as isize)
                            * pixel_overlap(y - half, y + half, ky as isize);
                        let alpha = f64::from(px[3]) * w;
                        for ch in 0..3 {
                            sums[ch] += f64::from(px[ch]) * alpha;
                        }
                        sums[3] += alpha;
                        total += w;
                    }

                    let cursor = cursor_at(x, y, step);
                    let got = sample_average_multi(&samplers, &[cursor], &chunk_map);
                    let at = format!("stride {stride}, step {step}, {nodata:?} at ({x}, {y})");
                    if sums[3] <= 0.0 {
                        assert_eq!(got, [0; 4], "{at}");
                        continue;
                    }
                    for ch in 0..4 {
                        let divisor = if ch < 3 { sums[3] } else { total };
                        let error = (f64::from(got[ch]) - sums[ch] / divisor).abs();
                        assert!(error <= 0.5 + 1e-9, "{at}: {got:?}, {sums:?}, {total}");
                    }
                }
            }
        }
    }

    #[test]
    fn average_of_very_long_rows_skips_nodata() {
        // More pixels than are summed at once, with nodata on both sides of the boundary
        let len = (1 << 16) + 10;
        let nodata = [0, (1 << 16) - 1, 1 << 16, len - 1];
        let value = |i| if nodata.contains(&i) { 200 } else { 255 };
        let data: Vec<u8> = (0..len).map(value).collect();
        let nodata_mask: Vec<bool> = (0..len).map(|i| nodata.contains(&i)).collect();
        let mut acc = AverageAccum::default();
        let pixels = PixelRow {
            stride: 1,
            data: &data,
            nodata_mask: &nodata_mask,
        };
        acc.add(pixels, 0.5);
        let count = 0.5 * (len - nodata.len()) as f64;
        assert_eq!((acc.w, acc.a), (count, count * 255.0));
        assert_eq!(acc.rgb, [count * 255.0 * 255.0; 3]);
    }

    #[test]
    fn nearest_pixel_includes_both_edges() {
        for (t, expected) in [
            (-0.51, -1),
            (-0.5 - 1e-9, 0),
            (-0.5, 0),
            (0.0, 0),
            (0.49, 0),
            (0.5 - 1e-9, 1),
            (0.5, 1),
            (3.5 - 1e-9, 3),
            (3.5, 3),
            (3.5 + 1e-9, 3),
            (3.51, 4),
        ] {
            assert_eq!(nearest_pixel(t, 4), expected, "{t}");
        }
    }

    fn cursor_at(x: f64, y: f64, step: f64) -> RowSampleCursor {
        RowSampleCursor {
            source_idx: 0,
            x,
            y,
            dx: step,
            dy: 0.0,
            row_dx: 0.0,
            row_dy: step,
            row_ddx: 0.0,
            row_ddy: 0.0,
            next_switch: TILE_SIZE,
        }
    }

    #[test]
    fn average_equals_bilinear_when_upsampling() {
        let (samplers, chunk_map) = test_source();
        // Footprints from 1/64 of a source pixel up to exactly one source pixel.
        for step in [1.0 / 64.0, 0.25, 1.0] {
            // Positions inside, on the edges of, and just outside the raster.
            for yi in -12..=44 {
                for xi in -12..=54 {
                    let (x, y) = (xi as f64 * 0.1, yi as f64 * 0.1);
                    let c = cursor_at(x, y, step);
                    let average = sample_average_multi(&samplers, &[c], &chunk_map);
                    let bilinear =
                        sample_bilinear_opt(&samplers, 0, x, y, &chunk_map).unwrap_or([0, 0, 0, 0]);
                    for ch in 0..4 {
                        assert!(
                            average[ch].abs_diff(bilinear[ch]) <= 1,
                            "step {step} at ({x}, {y}): average {average:?} vs bilinear {bilinear:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn average_downsampling_is_the_area_weighted_mean() {
        let (samplers, chunk_map) = test_source();
        // A 2x2 px footprint centered on the corner shared by pixels (1..=2, 1..=2):
        // each of the four is fully covered, across a chunk boundary in both axes.
        let c = cursor_at(1.5, 1.5, 2.0);
        let got = sample_average_multi(&samplers, &[c], &chunk_map);
        // R = 50 * x -> mean of 50, 100; G = 60 * y + 7 -> mean of 67, 127.
        assert_eq!((got[0], got[1], got[3]), (75, 97, 255));

        // Shifted by half a pixel: columns 1, 2, 3 weigh 0.5, 1, 0.5.
        let c = cursor_at(2.0, 1.5, 2.0);
        let got = sample_average_multi(&samplers, &[c], &chunk_map);
        assert_eq!((got[0], got[1], got[3]), (100, 97, 255));

        // Nodata pixels are excluded and the rest renormalized: drop pixel (1, 1).
        let (samplers, chunk_map) = source_from_pixels(4, test_pixel, &[(1, 1)]);
        let c = cursor_at(1.5, 1.5, 2.0);
        let got = sample_average_multi(&samplers, &[c], &chunk_map);
        // R over (2,1), (1,2), (2,2) = (100 + 50 + 100) / 3.
        assert_eq!((got[0], got[3]), (83, 255));
    }
}
