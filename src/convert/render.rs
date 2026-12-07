use std::collections::HashMap;

use crate::cli::Resampling;
use crate::resample::{NoDataSpec, Pt, lerp};

use super::TILE_SIZE;
use super::cache::{ChunkData, ChunkKey};
use super::source::SourceSampler;

#[derive(Clone, Copy)]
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
}

pub(super) fn render_tile_chunked(
    sources: &mut [SourceSampler],
    selected: &[(usize, [Pt; 4])],
    resampling: Resampling,
    nodata: Option<NoDataSpec>,
    chunk_map: &HashMap<ChunkKey, ChunkData>,
    out: &mut Vec<u8>,
) -> Result<(), Box<dyn std::error::Error>> {
    out.clear();
    out.resize(TILE_SIZE * TILE_SIZE * 4, 0);
    // Match once per tile so each method gets its own monomorphized pixel loop.
    match resampling {
        Resampling::Nearest => fill_tile(out, selected, |cursors| {
            first_valid(cursors, |c| {
                sample_nearest_opt(sources, c.source_idx, c.x, c.y, nodata, chunk_map)
            })
        }),
        Resampling::Bilinear => fill_tile(out, selected, |cursors| {
            first_valid(cursors, |c| {
                sample_bilinear_opt(sources, c.source_idx, c.x, c.y, nodata, chunk_map)
            })
        }),
        Resampling::Average => fill_tile(out, selected, |cursors| {
            Ok(sample_average_multi(sources, cursors, nodata, chunk_map))
        }),
    }
}

/// Multi-source policy for point samplers: the first source in input order that yields a
/// valid sample wins; transparent if none does.
fn first_valid(
    cursors: &[RowSampleCursor],
    mut sample: impl FnMut(&RowSampleCursor) -> Result<Option<[u8; 4]>, Box<dyn std::error::Error>>,
) -> Result<[u8; 4], Box<dyn std::error::Error>> {
    for c in cursors {
        if let Some(px) = sample(c)? {
            return Ok(px);
        }
    }
    Ok([0, 0, 0, 0])
}

/// Output pixels 0 and `TILE_SIZE - 1` sit on opposite tile edges, so one output pixel
/// step is `1 / pixel_step_denom()` of the tile.
pub(super) fn pixel_step_denom() -> f64 {
    (TILE_SIZE as f64 - 1.0).max(1.0)
}

/// Source pixels to load beyond a tile's raster-space bbox (`bbox_w` x `bbox_h`) so that
/// every pixel `resampling` reads lies in a loaded chunk.
pub(super) fn source_margin(resampling: Resampling, bbox_w: f64, bbox_h: f64) -> (f64, f64) {
    match resampling {
        // Bilinear reads one neighbor beyond the sample point.
        Resampling::Nearest | Resampling::Bilinear => (1.0, 1.0),
        // Average reads each output pixel's footprint; its half-extent is at most bbox / denom.
        Resampling::Average => {
            let denom = pixel_step_denom();
            (1.0 + bbox_w / denom, 1.0 + bbox_h / denom)
        }
    }
}

fn fill_tile(
    out: &mut [u8],
    selected: &[(usize, [Pt; 4])],
    mut sample: impl FnMut(&[RowSampleCursor]) -> Result<[u8; 4], Box<dyn std::error::Error>>,
) -> Result<(), Box<dyn std::error::Error>> {
    // Render one TILE_SIZE x TILE_SIZE output tile in scanline order.
    let denom = pixel_step_denom();
    let mut cursors = Vec::with_capacity(selected.len());
    for (j, row) in out
        .as_chunks_mut::<{ TILE_SIZE * 4 }>()
        .0
        .iter_mut()
        .enumerate()
    {
        let v = if TILE_SIZE > 1 { j as f64 / denom } else { 0.0 };
        refill_row_cursors(&mut cursors, selected, v, denom);
        for dst in row.as_chunks_mut::<4>().0 {
            *dst = sample(&cursors)?;
            advance_cursors(&mut cursors);
        }
    }
    Ok(())
}

fn refill_row_cursors(
    cursors: &mut Vec<RowSampleCursor>,
    selected: &[(usize, [Pt; 4])],
    v: f64,
    denom: f64,
) {
    // Precompute per-row affine stepping so inner loops use only additions.
    cursors.clear();
    for (source_idx, corners) in selected {
        let left = lerp(corners[0], corners[3], v);
        let right = lerp(corners[1], corners[2], v);
        let dx = (right.x - left.x) / denom;
        let dy = (right.y - left.y) / denom;
        // The corner mapping is bilinear in (u, v), so the per-row step is
        // lerp(LL - UL, LR - UR, u) / denom: constant down a column, linear along a row.
        let left_row_x = (corners[3].x - corners[0].x) / denom;
        let left_row_y = (corners[3].y - corners[0].y) / denom;
        let right_row_x = (corners[2].x - corners[1].x) / denom;
        let right_row_y = (corners[2].y - corners[1].y) / denom;
        cursors.push(RowSampleCursor {
            source_idx: *source_idx,
            x: left.x,
            y: left.y,
            dx,
            dy,
            row_dx: left_row_x,
            row_dy: left_row_y,
            row_ddx: (right_row_x - left_row_x) / denom,
            row_ddy: (right_row_y - left_row_y) / denom,
        });
    }
}

fn advance_cursors(cursors: &mut [RowSampleCursor]) {
    // Hot-path update used once per output pixel.
    for c in cursors {
        c.x += c.dx;
        c.y += c.dy;
        c.row_dx += c.row_ddx;
        c.row_dy += c.row_ddy;
    }
}

/// Smallest footprint half-extent, so a degenerate footprint still covers the pixel under the cursor.
const MIN_FOOTPRINT_HALF_EXTENT: f64 = 1e-6;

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

fn sample_average_multi(
    samplers: &[SourceSampler],
    cursors: &[RowSampleCursor],
    nodata: Option<NoDataSpec>,
    chunk_map: &HashMap<ChunkKey, ChunkData>,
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
        let (acc, area) = accumulate_average(&samplers[c.source_idx], c, nodata, chunk_map);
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
        out[ch] = (total.rgb[ch] / total.a).round().clamp(0.0, 255.0) as u8;
    }
    out[3] = (total.a / total.w).round().clamp(0.0, 255.0) as u8;
    out
}

/// Accumulate one source's valid pixels over the cursor's footprint.
/// Returns the sums and the footprint area (both in that source's pixel units).
fn accumulate_average(
    sampler: &SourceSampler,
    c: &RowSampleCursor,
    nodata: Option<NoDataSpec>,
    chunk_map: &HashMap<ChunkKey, ChunkData>,
) -> (AverageAccum, f64) {
    // The output pixel's footprint in source space is the parallelogram spanned by the
    // column step (dx, dy) and the row step (row_dx, row_dy). Approximate it by its
    // axis-aligned bounding box and weight each source pixel by its overlap area.
    let hx = (0.5 * (c.dx.abs() + c.row_dx.abs())).max(MIN_FOOTPRINT_HALF_EXTENT);
    let hy = (0.5 * (c.dy.abs() + c.row_dy.abs())).max(MIN_FOOTPRINT_HALF_EXTENT);
    let area = 4.0 * hx * hy;
    let (x_lo, x_hi) = (c.x - hx, c.x + hx);
    let (y_lo, y_hi) = (c.y - hy, c.y + hy);
    let kx_min = (x_lo + 0.5).floor() as isize;
    let kx_max = (x_hi + 0.5).ceil() as isize - 1;
    let ky_min = (y_lo + 0.5).floor() as isize;
    let ky_max = (y_hi + 0.5).ceil() as isize - 1;
    // Visit only the part inside the image, so footprints far larger than the raster
    // (very low zooms) or beside it cost no more than the pixels actually read.
    // Weights still use the unclamped box.
    let width = sampler.reader.width as isize;
    let height = sampler.reader.height as isize;
    let (vx_min, vx_max) = (kx_min.max(0), kx_max.min(width - 1));
    let (vy_min, vy_max) = (ky_min.max(0), ky_max.min(height - 1));
    let mut acc = AverageAccum::default();
    if vx_min > vx_max || vy_min > vy_max {
        return (acc, area);
    }
    // Interior columns are fully covered (weight exactly 1); only the edge columns are partial.
    let wx_first = pixel_overlap(x_lo, x_hi, kx_min);
    let wx_last = pixel_overlap(x_lo, x_hi, kx_max);

    for ky in vy_min..=vy_max {
        let wy = pixel_overlap(y_lo, y_hi, ky);
        sampler.for_each_pixel_in_row(c.source_idx, ky, vx_min, vx_max, chunk_map, |kx, px| {
            if let Some(nd) = nodata
                && nd.is_nodata(px)
            {
                return;
            }
            let wx = if kx == kx_min {
                wx_first
            } else if kx == kx_max {
                wx_last
            } else {
                1.0
            };
            let w = wx * wy;
            let wa = w * px[3] as f64;
            acc.w += w;
            acc.a += wa;
            for ch in 0..3 {
                acc.rgb[ch] += px[ch] as f64 * wa;
            }
        });
    }
    (acc, area)
}

fn sample_nearest_opt(
    samplers: &mut [SourceSampler],
    source_idx: usize,
    x: f64,
    y: f64,
    nodata: Option<NoDataSpec>,
    chunk_map: &HashMap<ChunkKey, ChunkData>,
) -> Result<Option<[u8; 4]>, Box<dyn std::error::Error>> {
    let xi = x.round() as isize;
    let yi = y.round() as isize;
    let Some(px) = samplers[source_idx].sample_pixel_opt(source_idx, xi, yi, chunk_map)? else {
        return Ok(None);
    };
    if let Some(nd) = nodata
        && nd.is_nodata(px)
    {
        return Ok(None);
    }
    Ok(Some(px))
}

fn sample_bilinear_opt(
    samplers: &mut [SourceSampler],
    source_idx: usize,
    x: f64,
    y: f64,
    nodata: Option<NoDataSpec>,
    chunk_map: &HashMap<ChunkKey, ChunkData>,
) -> Result<Option<[u8; 4]>, Box<dyn std::error::Error>> {
    let x0 = x.floor();
    let y0 = y.floor();
    let x1 = x0 + 1.0;
    let y1 = y0 + 1.0;
    let tx = x - x0;
    let ty = y - y0;

    // Weighted 2x2 neighborhood around (x, y); invalid/nodata neighbors are skipped.
    let samples = [
        (
            samplers[source_idx].sample_pixel_opt(
                source_idx,
                x0 as isize,
                y0 as isize,
                chunk_map,
            )?,
            (1.0 - tx) * (1.0 - ty),
        ),
        (
            samplers[source_idx].sample_pixel_opt(
                source_idx,
                x1 as isize,
                y0 as isize,
                chunk_map,
            )?,
            tx * (1.0 - ty),
        ),
        (
            samplers[source_idx].sample_pixel_opt(
                source_idx,
                x0 as isize,
                y1 as isize,
                chunk_map,
            )?,
            (1.0 - tx) * ty,
        ),
        (
            samplers[source_idx].sample_pixel_opt(
                source_idx,
                x1 as isize,
                y1 as isize,
                chunk_map,
            )?,
            tx * ty,
        ),
    ];

    let mut acc = [0.0_f64; 4];
    let mut wsum = 0.0_f64;
    for (px, w) in samples {
        let Some(px) = px else {
            continue;
        };
        if let Some(nd) = nodata
            && nd.is_nodata(px)
        {
            continue;
        }
        wsum += w;
        for c in 0..4 {
            acc[c] += px[c] as f64 * w;
        }
    }

    if wsum <= f64::EPSILON {
        return Ok(None);
    }

    let mut out = [0_u8; 4];
    for c in 0..4 {
        out[c] = (acc[c] / wsum).round().clamp(0.0, 255.0) as u8;
    }
    Ok(Some(out))
}
