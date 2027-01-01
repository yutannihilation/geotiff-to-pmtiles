pub(crate) mod cache;
mod render;
mod source;

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::BufReader;
use std::path::PathBuf;
use std::sync::mpsc;

use pmtiles::{Compression, PmTilesWriter, TileCoord, TileId, TileType};
use rayon::prelude::*;
use tiff::ColorType;
use tiff::decoder::Decoder;

use crate::cli::{PngCompression, Resampling, TileFormat};
use crate::resample::{
    Georef, MAX_REPROJECTION_ERROR_PX, NoDataSpec, ORIGIN_SHIFT, SourceMetadata,
    TAG_PLANAR_CONFIGURATION, TILE_SIZE, TileBounds, TileMapping, WORLD_WIDTH, nearest_x,
    parse_nodata, source_bounds_merc, tile_bounds_webmerc, tile_mapping_in_georef_raster,
    web_mercator_to_lonlat, webmerc_to_tile, zoom_for_tile_size,
};

use self::cache::{ChunkData, ChunkKey};
use self::render::{render_tile_chunked, source_margin};
use self::source::{
    ChunkLayout, ChunkedTiffSampler, SourceSampler, check_ycbcr_support, normalize_decoding_result,
    ycbcr_to_rgb,
};

/// Default batch size for tile processing. Controls memory: each batch pre-loads
/// all needed TIFF chunks before rendering.
const BATCH_SIZE: usize = 256;

#[allow(dead_code)]
pub struct ConvertOptions<'a> {
    pub src_crs: Option<&'a str>,
    pub nodata: Option<&'a str>,
    pub min_zoom: Option<u8>,
    pub max_zoom: Option<u8>,
    pub resampling: Resampling,
    pub tile_format: TileFormat,
    pub avif_quality: u8,
    pub avif_speed: u8,
    pub png_compression: PngCompression,
    pub webp_quality: u8,
}

struct SourceSpec {
    width: usize,
    height: usize,
    georef: Georef,
    /// Pre-computed chunk layout.
    layout: ChunkLayout,
}

impl SourceSpec {
    fn from_meta(meta: SourceMetadata, layout: ChunkLayout) -> Self {
        Self {
            width: meta.width,
            height: meta.height,
            georef: meta.georef,
            layout,
        }
    }
}

/// The part of a source between two antimeridians. Most sources have only one.
///
/// Longitudes of a source can be outside of ±180° (e.g. 0° to 360°), while tiles are
/// always inside. A tile at -170° is rendered from the pixels at 190° by moving it
/// by `x_shift`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct SourcePart {
    source_idx: usize,
    /// From the world of the tiles to the coordinates of the source: a multiple of
    /// [`WORLD_WIDTH`].
    x_shift: f64,
    // Bounds in the world of the tiles, in Web Mercator metres
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
    /// Width of a source pixel.
    pixel_width: f64,
}

impl SourcePart {
    /// Split the bounds `(min_x, min_y, max_x, max_y)` of a source that is `width` pixels
    /// wide at the antimeridians. `x` can be outside of the world.
    ///
    /// The edges of a raster can exceed the antimeridian by half a pixel or by a rounding
    /// error. Such an excess is dropped, or the raster would get tiles on the opposite
    /// side of the world.
    fn split(
        source_idx: usize,
        (min_x, min_y, max_x, max_y): (f64, f64, f64, f64),
        width: usize,
    ) -> Vec<Self> {
        let pixel_width = (max_x - min_x) / width as f64;
        // Half a pixel and a rounding error
        let tolerance = 0.51 * pixel_width;
        let first = ((min_x + tolerance + ORIGIN_SHIFT) / WORLD_WIDTH).floor() as i64;
        let last = ((max_x - tolerance + ORIGIN_SHIFT) / WORLD_WIDTH).ceil() as i64 - 1;
        // `last` can be less than `first` if the raster is one pixel wide
        (first..=last.max(first))
            .map(|world| {
                let x_shift = world as f64 * WORLD_WIDTH;
                Self {
                    source_idx,
                    x_shift,
                    min_x: (min_x - x_shift).max(-ORIGIN_SHIFT),
                    min_y,
                    max_x: (max_x - x_shift).min(ORIGIN_SHIFT),
                    max_y,
                    pixel_width,
                }
            })
            .collect()
    }

    fn intersects(&self, tile: &TileBounds) -> bool {
        tile.ul.x <= self.max_x
            && tile.lr.x >= self.min_x
            && tile.lr.y <= self.max_y
            && tile.ul.y >= self.min_y
    }

    /// Whether the part can have samples for a tile. They reach slightly beyond the
    /// bounds. If the ends of a raster from 0° to 360° meet at the edge of a tile,
    /// both are needed on both sides, or there would be a gap.
    fn reaches(&self, tile: &TileBounds) -> bool {
        Self {
            min_x: self.min_x - self.pixel_width,
            max_x: self.max_x + self.pixel_width,
            ..*self
        }
        .intersects(tile)
    }
}

/// Ranges of tile columns (inclusive) at zoom level `z` that contain all `parts`,
/// without the columns between them.
fn tile_column_ranges(parts: &[SourcePart], z: u8) -> Vec<(u32, u32)> {
    let column = |x| webmerc_to_tile(x, 0.0, z).0;
    let mut ranges: Vec<_> = parts
        .iter()
        .map(|part| (column(part.min_x), column(part.max_x)))
        .collect();
    ranges.sort_unstable();
    ranges.dedup_by(|next, merged| {
        let overlaps = next.0 <= merged.1;
        if overlaps {
            merged.1 = merged.1.max(next.1);
        }
        overlaps
    });
    ranges
}

#[derive(Clone, Copy)]
struct TileJob {
    tile_id: u64,
    write_idx: usize,
    z: u8,
    x: u32,
    y: u32,
    locality_key: u64,
}

fn split_by_1_bits(mut value: u64) -> u64 {
    value &= 0x0000_0000_FFFF_FFFF;
    value = (value | (value << 16)) & 0x0000_FFFF_0000_FFFF;
    value = (value | (value << 8)) & 0x00FF_00FF_00FF_00FF;
    value = (value | (value << 4)) & 0x0F0F_0F0F_0F0F_0F0F;
    value = (value | (value << 2)) & 0x3333_3333_3333_3333;
    value = (value | (value << 1)) & 0x5555_5555_5555_5555;
    value
}

fn morton_key_2d(x: u64, y: u64) -> u64 {
    split_by_1_bits(x) | (split_by_1_bits(y) << 1)
}

fn tile_locality_key(z: u8, x: u32, y: u32, max_zoom: u8) -> u64 {
    let shift = (max_zoom - z) as u32;
    let nx = (((x as u64) << shift) << 1) | 1;
    let ny = (((y as u64) << shift) << 1) | 1;
    morton_key_2d(nx, ny)
}

/// Compute which TIFF chunks a tile needs from each source.
///
/// A source is selected twice if the tile needs two parts of it, e.g. both ends of a
/// raster from 0° to 360° in degrees. In most projected CRSs, a single mapping reaches all
/// parts, because longitudes that differ by 360° have the same coordinates.
fn compute_chunk_requirements(
    tile: (u8, u32, u32),
    source_specs: &[SourceSpec],
    source_parts: &[SourcePart],
    resampling: Resampling,
) -> (HashSet<ChunkKey>, Vec<(usize, TileMapping)>) {
    let (z, x, y) = tile;
    let bounds = tile_bounds_webmerc(z, x, y);
    let mut needed_chunks = HashSet::new();
    let mut selected_sources = Vec::new();
    let mut previous = None;

    for part in source_parts.iter().filter(|part| part.reaches(&bounds)) {
        let source_idx = part.source_idx;
        let spec = &source_specs[source_idx];
        let x_shift = if spec.georef.source_crs.wraps_longitudes() {
            0.0
        } else {
            part.x_shift
        };
        // The parts of a source are next to each other.
        if previous.replace((source_idx, x_shift)) == Some((source_idx, x_shift)) {
            continue;
        }
        let bounds = bounds.shifted_x(x_shift);
        let mapping =
            match tile_mapping_in_georef_raster(&spec.georef, &bounds, MAX_REPROJECTION_ERROR_PX) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("warning: z={z} x={x} y={y}: skipping source {source_idx}: {e}");
                    continue;
                }
            };

        // Raster-space bounding box over all control points of the mapping.
        let (mut min_rx, mut min_ry, mut max_rx, mut max_ry) = mapping.bbox();

        // Margin for the pixels the resampling kernel reads around each sample point.
        let (margin_x, margin_y) = source_margin(resampling, &mapping);
        min_rx = (min_rx - margin_x).max(0.0);
        min_ry = (min_ry - margin_y).max(0.0);
        max_rx = (max_rx + margin_x).min(spec.width as f64);
        max_ry = (max_ry + margin_y).min(spec.height as f64);

        // Map pixel bbox to chunk indices
        let layout = &spec.layout;
        let cw = layout.chunk_width as f64;
        let ch = layout.chunk_height as f64;
        let cx_min = (min_rx / cw).floor() as u32;
        let cx_max = (max_rx / cw).floor().min(layout.chunks_across as f64 - 1.0) as u32;
        let cy_min = (min_ry / ch).floor() as u32;
        let cy_max = (max_ry / ch).floor().min(layout.chunks_down as f64 - 1.0) as u32;

        for cy in cy_min..=cy_max {
            for cx in cx_min..=cx_max {
                let chunk_idx = cy * layout.chunks_across + cx;
                if chunk_idx < layout.chunk_count {
                    needed_chunks.insert(ChunkKey {
                        source_idx,
                        chunk_idx,
                    });
                }
            }
        }

        selected_sources.push((source_idx, mapping));
    }

    (needed_chunks, selected_sources)
}

/// Read and decompress needed TIFF chunks synchronously via the tiff crate.
fn read_chunks(
    needed_chunks: &HashSet<ChunkKey>,
    decoders: &mut [Decoder<BufReader<File>>],
    layouts: &[ChunkLayout],
) -> Result<HashMap<ChunkKey, ChunkData>, Box<dyn std::error::Error>> {
    if needed_chunks.is_empty() {
        return Ok(HashMap::new());
    }

    // Group chunks by source for sequential reads per decoder
    let mut by_source: HashMap<usize, Vec<u32>> = HashMap::new();
    for key in needed_chunks {
        by_source
            .entry(key.source_idx)
            .or_default()
            .push(key.chunk_idx);
    }

    let mut chunk_map = HashMap::with_capacity(needed_chunks.len());
    for (source_idx, chunk_indices) in &mut by_source {
        chunk_indices.sort_unstable();
        let layout = &layouts[*source_idx];
        let decoder = &mut decoders[*source_idx];
        let is_ycbcr = matches!(decoder.colortype(), Ok(ColorType::YCbCr(_)));

        for &chunk_idx in chunk_indices.iter() {
            let result = decoder.read_chunk(chunk_idx)?;
            let mut data = normalize_decoding_result(result);
            if is_ycbcr {
                ycbcr_to_rgb(&mut data);
            }

            let (cw, ch) = layout.chunk_data_dimensions(chunk_idx);
            let cw = cw as usize;
            let ch = ch as usize;
            let stride = if cw == 0 || ch == 0 {
                1
            } else {
                (data.len() / (cw * ch)).max(1)
            };

            chunk_map.insert(
                ChunkKey {
                    source_idx: *source_idx,
                    chunk_idx,
                },
                ChunkData {
                    width: cw,
                    height: ch,
                    stride,
                    data,
                },
            );
        }
    }

    Ok(chunk_map)
}

/// Build SourceSampler instances (layout metadata only, no file handles).
fn make_samplers(source_specs: &[SourceSpec]) -> Vec<SourceSampler> {
    let mut sources = Vec::with_capacity(source_specs.len());
    for spec in source_specs {
        let sampler = ChunkedTiffSampler::from_layout(&spec.layout)
            .expect("ChunkedTiffSampler::from_layout should not fail for validated layouts");
        sources.push(SourceSampler { reader: sampler });
    }
    sources
}

/// Bounds are `(min_x, min_y, max_x, max_y)`.
const EMPTY_BOUNDS: (f64, f64, f64, f64) = (
    f64::INFINITY,
    f64::INFINITY,
    f64::NEG_INFINITY,
    f64::NEG_INFINITY,
);

fn union_bounds(a: (f64, f64, f64, f64), b: (f64, f64, f64, f64)) -> (f64, f64, f64, f64) {
    (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3))
}

fn source_parts(sources: &[SourceSpec]) -> Result<Vec<SourcePart>, Box<dyn std::error::Error>> {
    let mut parts = Vec::with_capacity(sources.len());
    for (source_idx, source) in sources.iter().enumerate() {
        let bounds = source_bounds_merc(&source.georef, source.width, source.height)?;
        parts.extend(SourcePart::split(source_idx, bounds, source.width));
    }
    Ok(parts)
}

pub fn convert(
    input: &[String],
    output: &std::path::Path,
    options: ConvertOptions<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    let ConvertOptions {
        src_crs,
        nodata,
        min_zoom: min_zoom_opt,
        max_zoom: max_zoom_opt,
        resampling,
        tile_format,
        avif_quality,
        avif_speed,
        png_compression,
        webp_quality,
    } = options;
    let cli_nodata = parse_nodata(nodata)?;

    println!("Input args: {}; loading metadata...", input.join(" "));
    let sources_meta = crate::resample::load_source_metadata(input, src_crs)?;
    println!("Loaded metadata for {} source file(s)", sources_meta.len());

    // Use CLI --nodata if provided, otherwise fall back to GDAL_NODATA tags
    // (only when all sources agree on a single value).
    let nodata = if cli_nodata.is_some() {
        cli_nodata
    } else {
        let mut gdal_specs: HashSet<NoDataSpec> = HashSet::new();
        for meta in &sources_meta {
            if let Some(val) = meta.gdal_nodata.as_deref() {
                let trimmed = val.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match parse_nodata(Some(trimmed)) {
                    Ok(Some(spec)) => {
                        gdal_specs.insert(spec);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        eprintln!(
                            "Warning: ignoring unsupported GDAL_NODATA value `{trimmed}`: {e}"
                        );
                    }
                }
            }
        }

        match gdal_specs.len() {
            0 => None,
            1 => {
                let spec = gdal_specs.into_iter().next().unwrap();
                println!("Using GDAL_NODATA value from source(s)");
                Some(spec)
            }
            _ => {
                return Err(
                    "conflicting GDAL_NODATA values across input sources; please specify --nodata"
                        .into(),
                );
            }
        }
    };

    // Open all source TIFFs and compute layouts.
    let source_paths: Vec<_> = sources_meta.iter().map(|m| m.path.clone()).collect();
    let (mut decoders, layouts) = open_sources(&source_paths)?;

    let source_specs: Vec<SourceSpec> = sources_meta
        .into_iter()
        .zip(layouts.iter().cloned())
        .map(|(meta, layout)| SourceSpec::from_meta(meta, layout))
        .collect();

    let source_parts = source_parts(&source_specs)?;

    // Bounds of the tiles: the whole width of the world if a source crosses the antimeridian.
    let (min_x_merc, min_y_merc, max_x_merc, max_y_merc) = source_parts
        .iter()
        .map(|part| (part.min_x, part.min_y, part.max_x, part.max_y))
        .fold(EMPTY_BOUNDS, union_bounds);
    // The same in the coordinates of the sources, where such a source is in one piece.
    let (min_x_src, _, max_x_src, _) = source_parts
        .iter()
        .map(|part| {
            let (min_x, max_x) = (part.min_x + part.x_shift, part.max_x + part.x_shift);
            (min_x, part.min_y, max_x, part.max_y)
        })
        .fold(EMPTY_BOUNDS, union_bounds);

    let auto_min_zoom = zoom_for_tile_size((max_x_src - min_x_src).max(max_y_merc - min_y_merc));
    let min_zoom = min_zoom_opt.unwrap_or(auto_min_zoom);
    if min_zoom > 31 {
        return Err(format!("min_zoom must be <= 31, got {min_zoom}").into());
    }
    let max_zoom = max_zoom_opt.unwrap_or(min_zoom.saturating_add(3).min(31));
    if max_zoom > 31 {
        return Err(format!("max_zoom must be <= 31, got {max_zoom}").into());
    }
    if max_zoom < min_zoom {
        return Err(format!("max_zoom ({max_zoom}) must be >= min_zoom ({min_zoom})").into());
    }

    let (min_lon, min_lat) = web_mercator_to_lonlat(min_x_merc, min_y_merc);
    let (max_lon, max_lat) = web_mercator_to_lonlat(max_x_merc, max_y_merc);

    let center_x = (min_x_src + max_x_src) / 2.0;
    let (center_lon, _) = web_mercator_to_lonlat(nearest_x(center_x, 0.0), 0.0);
    let center_lat = (min_lat + max_lat) / 2.0;

    let pmtiles_tile_type = match tile_format {
        TileFormat::Avif => TileType::Avif,
        TileFormat::Png => TileType::Png,
        TileFormat::WebpLossless | TileFormat::WebpLossy => TileType::Webp,
    };

    let file = File::create(output)?;
    let mut writer = PmTilesWriter::new(pmtiles_tile_type)
        .tile_compression(Compression::None)
        .min_zoom(min_zoom)
        .max_zoom(max_zoom)
        .bounds(min_lon, min_lat, max_lon, max_lat)
        .center_zoom(min_zoom)
        .center(center_lon, center_lat)
        .create(file)?;

    println!("Input args: {}", input.join(" "));
    println!("Input files: {}", source_specs.len());
    println!("Output: {}", output.display());
    println!("Zoom range: {min_zoom}..{max_zoom}");
    match tile_format {
        TileFormat::Avif => println!("Format: AVIF (quality={avif_quality}, speed={avif_speed})"),
        TileFormat::Png => println!("Format: PNG (compression={png_compression:?})"),
        TileFormat::WebpLossless => println!("Format: WebP lossless"),
        TileFormat::WebpLossy => println!("Format: WebP lossy (quality={webp_quality})"),
    }

    let zoom_span = (max_zoom - min_zoom + 1) as usize;
    let mut skipped_empty_by_zoom = vec![0usize; zoom_span];
    let mut transparent_by_zoom = vec![0usize; zoom_span];
    let mut tiles_by_zoom = vec![0usize; zoom_span];
    let mut jobs = Vec::<TileJob>::new();

    for z in min_zoom..=max_zoom {
        let (_, y_min) = webmerc_to_tile(min_x_merc, max_y_merc, z);
        let (_, y_max) = webmerc_to_tile(max_x_merc, min_y_merc, z);
        let columns = tile_column_ranges(&source_parts, z);

        let column_count: usize = columns.iter().map(|(a, b)| (b - a + 1) as usize).sum();
        let tile_capacity = column_count * (y_max - y_min + 1) as usize;
        jobs.reserve(tile_capacity);
        for y in y_min..=y_max {
            for x in columns.iter().flat_map(|(first, last)| *first..=*last) {
                let bounds = tile_bounds_webmerc(z, x, y);
                let intersects_any = source_parts.iter().any(|part| part.intersects(&bounds));
                let zi = (z - min_zoom) as usize;
                if !intersects_any {
                    skipped_empty_by_zoom[zi] += 1;
                    continue;
                }
                let coord = TileCoord::new(z, x, y)?;
                let tile_id = TileId::from(coord).value();
                jobs.push(TileJob {
                    tile_id,
                    write_idx: 0,
                    z,
                    x,
                    y,
                    locality_key: tile_locality_key(z, x, y, max_zoom),
                });
                tiles_by_zoom[zi] += 1;
            }
        }
    }

    for z in min_zoom..=max_zoom {
        let zi = (z - min_zoom) as usize;
        let total_tiles = tiles_by_zoom[zi];
        let skipped_empty = skipped_empty_by_zoom[zi];
        if skipped_empty > 0 {
            println!("z={z}: skipped {skipped_empty} empty tile(s)");
        }
        println!("z={z}: rendering {total_tiles} tile(s)");
    }

    let total_tiles = jobs.len();
    println!("rendering {} tile(s) [0%]", total_tiles);

    // Write order: strict PMTiles tile_id ascending for clustered output.
    let mut write_jobs = jobs;
    write_jobs.sort_by_key(|job| job.tile_id);
    for (write_idx, job) in write_jobs.iter_mut().enumerate() {
        job.write_idx = write_idx;
    }

    // Render order: spatial proximity across zoom levels for better chunk cache reuse.
    let mut render_jobs = write_jobs.clone();
    render_jobs.sort_by_key(|job| (job.locality_key, job.z));

    // --- Batch-based pipeline ---
    //
    //   Phase 1 (main thread, CPU): Compute which TIFF chunks each tile needs
    //   Phase 2 (main thread, sync I/O): Read + decompress + normalize all needed chunks
    //   Phase 3 (rayon thread pool): Render tiles from pre-loaded chunks + encode (AVIF, WebP, or PNG)
    //   Phase 4 (main thread): Write encoded tiles to PMTiles

    let avif_encoder = match tile_format {
        TileFormat::Avif => Some(crate::resample::make_avif_encoder(avif_speed, avif_quality)),
        _ => None,
    };
    let (encoded_tx, encoded_rx) = mpsc::channel::<(usize, Result<Option<Vec<u8>>, String>)>();
    let mut next_to_write = 0usize;
    let mut ready_by_write_idx = vec![None::<Option<Vec<u8>>>; total_tiles];
    let mut render_error: Option<String> = None;
    let mut reported_bucket = 0usize;

    for batch in render_jobs.chunks(BATCH_SIZE) {
        // Phase 1: Compute chunk requirements for all tiles in this batch (rayon).
        #[allow(clippy::type_complexity)]
        let batch_results: Vec<(TileJob, HashSet<ChunkKey>, Vec<(usize, TileMapping)>)> = batch
            .par_iter()
            .map(|job| {
                let (chunks, selected) = compute_chunk_requirements(
                    (job.z, job.x, job.y),
                    &source_specs,
                    &source_parts,
                    resampling,
                );
                (*job, chunks, selected)
            })
            .collect();
        let mut batch_chunks = HashSet::new();
        let batch_selections: Vec<(TileJob, Vec<(usize, TileMapping)>)> = batch_results
            .into_iter()
            .map(|(job, chunks, selected)| {
                batch_chunks.extend(chunks);
                (job, selected)
            })
            .collect();

        // Phase 2: Read all needed chunks synchronously
        let chunk_map = read_chunks(&batch_chunks, &mut decoders, &layouts)?;

        // Phase 3: Render tiles in parallel with rayon
        let tx = encoded_tx.clone();
        batch_selections
            .par_iter()
            .map_init(
                || {
                    (
                        make_samplers(&source_specs),
                        Vec::with_capacity(TILE_SIZE * TILE_SIZE * 4),
                    )
                },
                |(sources, rgba_buf), (job, selected)| {
                    let result = render_tile_chunked(
                        sources, selected, resampling, nodata, &chunk_map, rgba_buf,
                    )
                    .and_then(|()| {
                        if rgba_buf.as_chunks::<4>().0.iter().all(|px| px[3] == 0) {
                            return Ok(None);
                        }
                        let encoded = match tile_format {
                            TileFormat::Avif => crate::resample::encode_avif(
                                avif_encoder.as_ref().expect("avif_encoder must be set"),
                                rgba_buf,
                            )?,
                            TileFormat::Png => {
                                let compression = match png_compression {
                                    PngCompression::Fast => png::Compression::Fast,
                                    PngCompression::Balanced => png::Compression::Balanced,
                                    PngCompression::High => png::Compression::High,
                                };
                                crate::resample::encode_png(rgba_buf, compression)?
                            }
                            TileFormat::WebpLossless => {
                                crate::resample::encode_webp(rgba_buf, None)?
                            }
                            TileFormat::WebpLossy => {
                                crate::resample::encode_webp(rgba_buf, Some(webp_quality))?
                            }
                        };
                        Ok(Some(encoded))
                    })
                    .map_err(|e| e.to_string());

                    let _ = tx.send((job.write_idx, result));
                },
            )
            .for_each(|_| {});

        // Phase 4: Drain results from this batch and write in order
        while let Ok((done_write_idx, encoded)) = encoded_rx.try_recv() {
            let avif = match encoded {
                Ok(avif) => avif,
                Err(msg) => {
                    render_error = Some(format!("tile render/encode failed: {msg}"));
                    break;
                }
            };
            ready_by_write_idx[done_write_idx] = Some(avif);
        }

        // Flush any tiles that are ready to write in order
        while next_to_write < total_tiles {
            let Some(bytes_opt) = ready_by_write_idx[next_to_write].take() else {
                break;
            };
            let write_job = write_jobs[next_to_write];
            let write_z = write_job.z;
            let write_x = write_job.x;
            let write_y = write_job.y;
            let zi = (write_z - min_zoom) as usize;
            let Some(bytes) = bytes_opt else {
                transparent_by_zoom[zi] += 1;
                next_to_write += 1;
                let percent = (next_to_write * 100) / total_tiles.max(1);
                let bucket = percent / 10;
                if bucket > reported_bucket {
                    reported_bucket = bucket;
                    println!("{percent}% ({next_to_write}/{total_tiles})");
                }
                continue;
            };
            let coord = TileCoord::new(write_z, write_x, write_y)?;
            writer.add_tile(coord, &bytes)?;
            next_to_write += 1;
            let percent = (next_to_write * 100) / total_tiles.max(1);
            let bucket = percent / 10;
            if bucket > reported_bucket {
                reported_bucket = bucket;
                println!("{percent}% ({next_to_write}/{total_tiles})");
            }
        }

        if render_error.is_some() {
            break;
        }
    }
    drop(encoded_tx);

    if let Some(err) = render_error {
        return Err(err.into());
    }
    if next_to_write != total_tiles {
        return Err(format!("expected {total_tiles} tile(s), wrote {next_to_write}").into());
    }

    for z in min_zoom..=max_zoom {
        let zi = (z - min_zoom) as usize;
        let skipped_transparent = transparent_by_zoom[zi];
        if skipped_transparent > 0 {
            println!("z={z}: skipped {skipped_transparent} fully transparent tile(s)");
        }
        println!("z={z}: complete [100%]");
    }

    writer.finalize()?;
    Ok(())
}

/// Open all source TIFFs as sync Decoders and compute their chunk layouts.
type SourceDecoders = (Vec<Decoder<BufReader<File>>>, Vec<ChunkLayout>);

fn open_sources(paths: &[PathBuf]) -> Result<SourceDecoders, Box<dyn std::error::Error>> {
    let mut decoders = Vec::with_capacity(paths.len());
    let mut layouts = Vec::with_capacity(paths.len());

    for path in paths {
        let file = File::open(path)?;
        let mut decoder = Decoder::new(BufReader::new(file))?;

        let layout = ChunkLayout::from_decoder(&mut decoder).map_err(|e| {
            format!(
                "{}: unsupported TIFF layout (no valid chunk layout): {e}",
                path.display()
            )
        })?;

        // Check planar configuration — only chunky is supported
        let planar = decoder
            .get_tag_u32(TAG_PLANAR_CONFIGURATION)
            .ok()
            .map(|v| v as u16)
            .unwrap_or(1);
        if planar == 2 {
            return Err(format!(
                "{}: planar TIFF configuration is not supported",
                path.display()
            )
            .into());
        }

        // Reject what `read_chunks()` can't handle before the output file is created.
        decoder
            .image_chunk_buffer_layout(0)
            .map_err(Into::into)
            .and_then(|_| check_ycbcr_support(&mut decoder))
            .map_err(|e| {
                format!(
                    "{0}: unsupported pixel format: {e}. Convert it to RGB, e.g. `gdal_translate -co TILED=YES -co COMPRESS=DEFLATE {0} <output>`",
                    path.display()
                )
            })?;

        decoders.push(decoder);
        layouts.push(layout);
    }

    Ok((decoders, layouts))
}

#[cfg(test)]
mod tests {
    use super::source::TAG_YCBCR_COEFFICIENTS;
    use super::*;
    use crate::resample::{Crs, GeoTransform, Pt};
    use tiff::encoder::{Rational, TiffEncoder, colortype};
    use tiff::tags::Tag;

    /// Bounds in Web Mercator between two longitudes.
    fn lon_bounds(west: f64, east: f64) -> (f64, f64, f64, f64) {
        let x = |lon: f64| lon / 180.0 * ORIGIN_SHIFT;
        (x(west), -1.0, x(east), 1.0)
    }

    /// Parts of a raster as `(offset, west, east)` in degrees.
    fn split_lon(west: f64, east: f64, width: usize) -> Vec<(f64, f64, f64)> {
        let deg = |x: f64| (x / ORIGIN_SHIFT * 180.0 * 1e6).round() / 1e6;
        SourcePart::split(0, lon_bounds(west, east), width)
            .iter()
            .map(|p| (deg(p.x_shift), deg(p.min_x), deg(p.max_x)))
            .collect()
    }

    #[test]
    fn sources_are_split_at_the_antimeridian() {
        for (west, east, expected) in [
            (10.0, 20.0, vec![(0.0, 10.0, 20.0)]),
            (-180.0, 180.0, vec![(0.0, -180.0, 180.0)]),
            (0.0, 360.0, vec![(0.0, 0.0, 180.0), (360.0, -180.0, 0.0)]),
            (-360.0, 0.0, vec![(-360.0, 0.0, 180.0), (0.0, -180.0, 0.0)]),
            (
                170.0,
                190.0,
                vec![(0.0, 170.0, 180.0), (360.0, -180.0, -170.0)],
            ),
            (200.0, 210.0, vec![(360.0, -160.0, -150.0)]),
            (180.0, 190.0, vec![(360.0, -180.0, -170.0)]),
        ] {
            assert_eq!(split_lon(west, east, 100), expected, "{west} to {east}");
        }
    }

    #[test]
    fn edges_slightly_beyond_the_antimeridian_are_not_a_part() {
        // Rounding error, and half a pixel
        for excess in [1e-7, 0.05] {
            assert_eq!(split_lon(170.0, 180.0 + excess, 100), [(0.0, 170.0, 180.0)]);
            assert_eq!(
                split_lon(-180.0 - excess, -170.0, 100),
                [(0.0, -180.0, -170.0)]
            );
        }
        // More than that is a part.
        assert_eq!(split_lon(170.0, 180.1, 101).len(), 2);
        // A raster that is one pixel wide still has one part.
        assert_eq!(split_lon(179.0, 182.0, 1).len(), 1);
    }

    #[test]
    fn both_ends_of_a_global_raster_reach_the_tile_at_the_seam() {
        // 10° per pixel, and the ends meet at 2°, slightly east of the tile
        let parts = SourcePart::split(0, lon_bounds(2.0, 362.0), 36);
        let tile = TileBounds {
            ul: Pt {
                x: -ORIGIN_SHIFT / 2.0,
                y: 1.0,
            },
            ur: Pt { x: 0.0, y: 1.0 },
            lr: Pt { x: 0.0, y: -1.0 },
            ll: Pt {
                x: -ORIGIN_SHIFT / 2.0,
                y: -1.0,
            },
        };
        assert!(parts.len() == 2 && parts.iter().all(|part| part.reaches(&tile)));
    }

    #[test]
    fn tile_columns_between_parts_are_left_out() {
        let parts = |ranges: &[(f64, f64)]| -> Vec<_> {
            ranges
                .iter()
                .flat_map(|&(west, east)| SourcePart::split(0, lon_bounds(west, east), 100))
                .collect()
        };
        let crossing = parts(&[(170.0, 190.0)]);
        assert_eq!(tile_column_ranges(&crossing, 0), [(0, 0)]);
        assert_eq!(tile_column_ranges(&crossing, 6), [(0, 1), (62, 63)]);
        let overlapping = parts(&[(100.0, 140.0), (-100.0, 10.0), (-90.0, -80.0), (0.0, 20.0)]);
        assert_eq!(tile_column_ranges(&overlapping, 3), [(1, 4), (6, 7)]);
    }

    /// Render a tile from an RGB raster.
    fn render_raster(
        name: &str,
        georef: Georef,
        (width, height): (usize, usize),
        data: &[u8],
        tile: (u8, u32, u32),
        resampling: Resampling,
    ) -> Vec<u8> {
        let path = std::env::temp_dir().join(format!(
            "geotiff_to_pmtiles_{}_{name}_{tile:?}_{resampling:?}.tif",
            std::process::id()
        ));
        TiffEncoder::new(File::create(&path).unwrap())
            .unwrap()
            .write_image::<colortype::RGB8>(width as u32, height as u32, data)
            .unwrap();
        let (mut decoders, layouts) = open_sources(std::slice::from_ref(&path)).unwrap();
        std::fs::remove_file(path).unwrap();

        let spec = SourceSpec {
            width,
            height,
            georef,
            layout: layouts[0].clone(),
        };
        let parts = source_parts(std::slice::from_ref(&spec)).unwrap();
        let (chunks, selected) =
            compute_chunk_requirements(tile, std::slice::from_ref(&spec), &parts, resampling);
        let chunk_map = read_chunks(&chunks, &mut decoders, &layouts).unwrap();
        let mut out = Vec::new();
        render_tile_chunked(
            &mut make_samplers(&[spec]),
            &selected,
            resampling,
            None,
            &chunk_map,
            &mut out,
        )
        .unwrap();
        out
    }

    /// Render a tile from a global raster of 36x17 pixels whose west edge is at `west`.
    /// The color depends only on the position on the earth.
    fn render_global_raster(west: i32, tile: (u8, u32, u32), resampling: Resampling) -> Vec<u8> {
        let (width, height) = (36, 17);
        let data: Vec<u8> = (0..height)
            .flat_map(|y| {
                (0..width).flat_map(move |x| {
                    let column = (x + west / 10).rem_euclid(width);
                    [column as u8 * 7, y as u8 * 15, 100]
                })
            })
            .collect();
        let georef = Georef {
            source_crs: Crs::parse("EPSG:4326").unwrap(),
            forward: GeoTransform::TiePointAndPixelScale {
                raster_x: 0.0,
                raster_y: 0.0,
                model_x: west as f64,
                model_y: 85.0,
                scale_x: 10.0,
                scale_y: 10.0,
            },
            raster_offset: 0.0,
        };
        render_raster(
            &format!("global_{west}"),
            georef,
            (width as usize, height as usize),
            &data,
            tile,
            resampling,
        )
    }

    #[test]
    fn longitudes_above_180_are_rendered_on_the_other_side() {
        let methods = [
            Resampling::Nearest,
            Resampling::Bilinear,
            Resampling::Average,
        ];
        methods.into_par_iter().for_each(|resampling| {
            // The ends of the 0-360° raster meet in the middle of z0 and at the east edge of
            // the z2 tile.
            for tile in [(0, 0, 0), (2, 1, 1)] {
                let expected = render_global_raster(-180, tile, resampling);
                for west in [0, 170] {
                    let got = render_global_raster(west, tile, resampling);
                    let mut compared = 0;
                    for (i, (got, expected)) in got
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .zip(expected.as_chunks::<4>().0)
                        .enumerate()
                    {
                        // The raster has its own ends at 180°.
                        if expected[3] == 0 {
                            continue;
                        }
                        compared += 1;
                        let is_close = got.iter().zip(expected).all(|(a, b)| a.abs_diff(*b) <= 1);
                        // Near the ends, the resampling differs: bilinear weights are
                        // renormalized there.
                        let lon = (i % TILE_SIZE) as f64 / 511.0 * 360.0 / f64::from(1 << tile.0)
                            + f64::from(tile.1) * 360.0 / f64::from(1 << tile.0)
                            - 180.0;
                        let from_end = |end: f64| {
                            let d = (lon - end).rem_euclid(360.0);
                            d.min(360.0 - d)
                        };
                        let near_end = from_end(180.0) <= 15.0 || from_end(west as f64) <= 15.0;
                        assert!(
                            is_close || near_end && got[3] == 255,
                            "{resampling:?} {tile:?} from {west}° at {lon}°: {got:?} != {expected:?}"
                        );
                    }
                    assert!(compared > 200_000, "{compared}");
                }
            }
        });
    }

    /// Render tiles from a raster of 100x100 pixels in a projected CRS, and check the color
    /// at each output pixel that is well inside of the raster or outside of it.
    fn check_projected_raster(crs: &str, upper_left: Pt, scale: f64, tiles: &[(u8, u32, u32)]) {
        let georef = || Georef {
            source_crs: Crs::parse(crs).unwrap(),
            forward: GeoTransform::TiePointAndPixelScale {
                raster_x: 0.0,
                raster_y: 0.0,
                model_x: upper_left.x,
                model_y: upper_left.y,
                scale_x: scale,
                scale_y: scale,
            },
            raster_offset: 0.0,
        };
        let data: Vec<u8> = (0..100)
            .flat_map(|y| (0..100).flat_map(move |x| [x * 2, y * 2, 100]))
            .collect();
        let source_crs = Crs::parse(crs).unwrap();
        let inverse = georef().forward.invert().unwrap();
        tiles.par_iter().for_each(|&tile| {
            let got = render_raster(
                &crs.replace(':', "_"),
                georef(),
                (100, 100),
                &data,
                tile,
                Resampling::Bilinear,
            );
            let bounds = tile_bounds_webmerc(tile.0, tile.1, tile.2);
            let step = (bounds.ur.x - bounds.ul.x) / render::pixel_step_denom();
            let mut compared = 0;
            // Every 7th pixel is enough and faster.
            for (i, got) in got.as_chunks::<4>().0.iter().enumerate().step_by(7) {
                let (row, column) = (i / TILE_SIZE, i % TILE_SIZE);
                let x = bounds.ul.x + column as f64 * step;
                let y = bounds.ul.y - row as f64 * step;
                // Position relative to the center of the first pixel
                let p = source_crs
                    .web_mercator_to_crs(x, y)
                    .map(|(x, y)| inverse.apply(Pt { x, y }))
                    .map_or((f64::NAN, f64::NAN), |p| (p.x - 0.5, p.y - 0.5));
                let is_within = |min, max| (min..max).contains(&p.0) && (min..max).contains(&p.1);
                if is_within(2.0, 97.0) {
                    compared += 1;
                    let is_close = (f64::from(got[0]) - p.0 * 2.0).abs() <= 3.0
                        && (f64::from(got[1]) - p.1 * 2.0).abs() <= 3.0;
                    assert!(
                        got[3] == 255 && is_close,
                        "{crs} {tile:?} ({column}, {row}): {got:?}, expected {p:?}"
                    );
                } else if !is_within(-3.0, 102.0) {
                    assert_eq!(got[3], 0, "{crs} {tile:?} ({column}, {row})");
                }
            }
            assert!(compared > 20, "{crs} {tile:?}: {compared}");
        });
    }

    #[test]
    fn projected_rasters_are_rendered_on_both_sides_of_the_antimeridian() {
        // 170° to 190° in Mercator with the central meridian at 150°
        let degree = 1f64.to_radians() * 6378137.0;
        let upper_left = Pt {
            x: 20.0 * degree,
            y: 10.0 * degree,
        };
        check_projected_raster(
            "EPSG:3832",
            upper_left,
            0.2 * degree,
            &[(0, 0, 0), (1, 0, 0), (1, 1, 0), (5, 0, 15), (5, 31, 15)],
        );
        // Around 180° at 60°N
        for (crs, x) in [("EPSG:32660", 667_000.0), ("EPSG:32601", 333_000.0)] {
            let upper_left = Pt {
                x: x - 50_000.0,
                y: 6_700_000.0,
            };
            check_projected_raster(
                crs,
                upper_left,
                1000.0,
                &[(4, 0, 4), (4, 15, 4), (8, 0, 74), (8, 255, 74)],
            );
        }
        // Around the South Pole
        let upper_left = Pt {
            x: -3_000_000.0,
            y: 3_000_000.0,
        };
        check_projected_raster(
            "EPSG:3031",
            upper_left,
            60_000.0,
            &[(0, 0, 0), (2, 0, 3), (2, 3, 3)],
        );
    }

    #[test]
    fn projected_raster_is_selected_once_if_a_tile_reaches_both_parts() {
        let spec = |crs: &str, west: f64, scale: f64| SourceSpec {
            width: 100,
            height: 100,
            georef: Georef {
                source_crs: Crs::parse(crs).unwrap(),
                forward: GeoTransform::TiePointAndPixelScale {
                    raster_x: 0.0,
                    raster_y: 50.0,
                    model_x: west,
                    model_y: 0.0,
                    scale_x: scale,
                    scale_y: scale,
                },
                raster_offset: 0.0,
            },
            layout: ChunkLayout::from_decoder(
                &mut Decoder::new(BufReader::new(
                    File::open(
                        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                            .join("tests/fixtures/ycbcr-jpeg.tif"),
                    )
                    .unwrap(),
                ))
                .unwrap(),
            )
            .unwrap(),
        };
        let degree = 1f64.to_radians() * 6378137.0;
        for (spec, expected) in [
            (spec("EPSG:3832", 20.0 * degree, 0.2 * degree), 1),
            (spec("EPSG:3857", 170.0 * degree, 0.2 * degree), 2),
            (spec("EPSG:4326", 170.0, 0.2), 2),
        ] {
            let specs = [spec];
            let parts = source_parts(&specs).unwrap();
            assert_eq!(parts.len(), 2);
            let (_, selected) =
                compute_chunk_requirements((0, 0, 0), &specs, &parts, Resampling::Average);
            assert_eq!(selected.len(), expected);
        }
    }

    /// Write a 2x1 uncompressed YCbCr TIFF to a temporary file and pass its path to `f`.
    fn with_ycbcr_tiff<T>(
        name: &str,
        coefficients: Option<[u32; 3]>,
        subsampling: [u16; 2],
        f: impl FnOnce(PathBuf) -> T,
    ) -> T {
        let path = std::env::temp_dir().join(format!(
            "geotiff_to_pmtiles_{}_{name}.tif",
            std::process::id()
        ));
        let mut encoder = TiffEncoder::new(File::create(&path).unwrap()).unwrap();
        let mut image = encoder.new_image::<colortype::YCbCr8>(2, 1).unwrap();
        if let Some(c) = coefficients {
            let c = c.map(|n| Rational { n, d: 10000 });
            image
                .encoder()
                .write_tag(TAG_YCBCR_COEFFICIENTS, &c[..])
                .unwrap();
        }
        image
            .encoder()
            .write_tag(Tag::ChromaSubsampling, &subsampling[..])
            .unwrap();
        // Red and mid gray
        image.write_data(&[76, 85, 255, 128, 128, 128]).unwrap();

        let result = f(path.clone());
        std::fs::remove_file(path).unwrap();
        result
    }

    /// Read all chunks of a file in the order of the index.
    fn read_all_chunks(path: PathBuf) -> Vec<ChunkData> {
        let (mut decoders, layouts) = open_sources(&[path]).unwrap();
        let keys: Vec<_> = (0..layouts[0].chunk_count)
            .map(|chunk_idx| ChunkKey {
                source_idx: 0,
                chunk_idx,
            })
            .collect();
        let needed = keys.iter().copied().collect();
        let mut chunks = read_chunks(&needed, &mut decoders, &layouts).unwrap();
        keys.iter().map(|k| chunks.remove(k).unwrap()).collect()
    }

    #[test]
    fn read_chunks_converts_ycbcr_to_rgb() {
        for (name, coefficients) in [
            ("default", None),
            ("standard_coefficients", Some([2990, 5870, 1140])),
        ] {
            let chunks = with_ycbcr_tiff(name, coefficients, [1, 1], read_all_chunks);
            assert_eq!(chunks[0].stride, 3);
            assert_eq!(chunks[0].data, [254, 0, 0, 128, 128, 128]);
        }
    }

    #[test]
    fn read_chunks_converts_jpeg_ycbcr_to_rgb() {
        // 24x32 pixels in 16x16 tiles, 4:2:0 subsampling. Each tile has a single color.
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ycbcr-jpeg.tif");
        let chunks = read_all_chunks(path);
        let expected = [[200, 30, 40], [30, 160, 60], [40, 50, 180], [240, 220, 90]];
        assert_eq!(chunks.len(), expected.len());
        for (i, (chunk, expected)) in chunks.iter().zip(expected).enumerate() {
            assert_eq!(chunk.width, if i % 2 == 0 { 16 } else { 8 });
            assert_eq!((chunk.height, chunk.stride), (16, 3));
            for px in chunk.data.as_chunks::<3>().0 {
                let is_close = px.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 2);
                assert!(is_close, "tile {i}: {px:?} != {expected:?}");
            }
        }
    }

    #[test]
    fn open_sources_rejects_unsupported_ycbcr() {
        for (name, coefficients, subsampling, expected) in [
            // ITU-R BT.709
            (
                "bt709",
                Some([2126, 7152, 722]),
                [1, 1],
                "YCbCrCoefficients",
            ),
            ("subsampled", None, [2, 2], "chroma subsampling"),
        ] {
            let err = with_ycbcr_tiff(name, coefficients, subsampling, |path| {
                open_sources(&[path]).err().unwrap().to_string()
            });
            assert!(err.contains(expected), "{err}");
        }
    }
}
