pub(crate) mod cache;
mod decoders;
mod render;
mod source;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use pmtiles::{Compression, PmTilesWriter, TileCoord, TileId, TileType};
use rayon::prelude::*;
use tiff::ColorType;

use crate::cli::{PngCompression, Resampling, TileFormat};
use crate::resample::{
    Bounds, Georef, MAX_REPROJECTION_ERROR_PX, NoDataSpec, ORIGIN_SHIFT, SourceMetadata,
    TAG_PLANAR_CONFIGURATION, TILE_SIZE, TileBounds, TileMapping, nearest_x, parse_nodata,
    pixel_width_merc, smallest_arc, source_bounds_merc, tile_bounds_webmerc,
    tile_mapping_in_georef_raster, web_mercator_to_lonlat, webmerc_to_tile, zoom_for_tile_size,
};

use self::cache::{ChunkData, ChunkKey};
use self::decoders::{DecoderPool, SourceDecoder};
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
    /// the width of the world. It is 0 if longitudes that differ by 360° have the same coordinates
    /// in the CRS of the source.
    x_shift: f64,
    /// Bounds in the world of the tiles, in Web Mercator metres.
    bounds: Bounds,
    /// Extent of a source pixel along x.
    pixel_width: f64,
}

impl SourcePart {
    /// Split a source. `bounds` can be outside of the world.
    fn split(source_idx: usize, bounds: Bounds, pixel_width: f64) -> impl Iterator<Item = Self> {
        // The edges of a raster can exceed the antimeridian by half a pixel or by a
        // rounding error. It must not get tiles on the opposite side of the world.
        bounds
            .split_at_antimeridian(0.51 * pixel_width)
            .map(move |(x_shift, bounds)| Self {
                source_idx,
                x_shift,
                bounds,
                pixel_width,
            })
    }

    /// Whether the part can have samples for a tile.
    ///
    /// A sample inside of the bounds can also use pixels beyond them. Without the margin,
    /// the ends of a raster from 0° to 360° would not be blended if they meet near the edge
    /// of a tile.
    fn reaches(&self, tile: &TileBounds) -> bool {
        Bounds {
            min_x: self.bounds.min_x - self.pixel_width,
            max_x: self.bounds.max_x + self.pixel_width,
            ..self.bounds
        }
        .intersects(tile)
    }
}

/// Tile columns at zoom level `z` that contain `parts`, without the ones between them.
fn tile_columns(parts: &[SourcePart], z: u8) -> BTreeSet<u32> {
    let column = |x| webmerc_to_tile(x, 0.0, z).0;
    parts
        .iter()
        .flat_map(|part| column(part.bounds.min_x)..=column(part.bounds.max_x))
        .collect()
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

    // Parts with the same shift share a mapping. They are next to each other.
    let mut reached: Vec<_> = source_parts
        .iter()
        .filter(|part| part.reaches(&bounds))
        .map(|part| (part.source_idx, part.x_shift))
        .collect();
    reached.dedup();

    for (source_idx, x_shift) in reached {
        let spec = &source_specs[source_idx];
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
        let bbox = mapping.bbox();

        // Margin for the pixels the resampling kernel reads around each sample point.
        let (margin_x, margin_y) = source_margin(resampling, &mapping);
        let min_rx = (bbox.min_x - margin_x).max(0.0);
        let min_ry = (bbox.min_y - margin_y).max(0.0);
        let max_rx = bbox.max_x + margin_x;
        let max_ry = bbox.max_y + margin_y;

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

/// Read and decompress a single chunk, and convert it to 8-bit gray or RGB, with or without alpha.
fn read_chunk(
    decoder: &mut SourceDecoder,
    layout: &ChunkLayout,
    chunk_idx: u32,
) -> Result<ChunkData, Box<dyn std::error::Error>> {
    let is_ycbcr = matches!(decoder.colortype(), Ok(ColorType::YCbCr(_)));
    let result = decoder.read_chunk(chunk_idx)?;
    let mut data = normalize_decoding_result(result);
    if is_ycbcr {
        ycbcr_to_rgb(&mut data);
    }

    let (width, height) = layout.chunk_data_dimensions(chunk_idx);
    let (width, height) = (width as usize, height as usize);
    let stride = if width == 0 || height == 0 {
        1
    } else {
        (data.len() / (width * height)).max(1)
    };
    Ok(ChunkData {
        width,
        height,
        stride,
        data,
    })
}

/// Read and decompress the needed TIFF chunks in parallel.
///
/// Chunks in `previous`, the result for the previous batch, are reused. The ones that are
/// no longer needed are dropped first, so that both batches are never in memory at once.
fn read_chunks(
    needed_chunks: &HashSet<ChunkKey>,
    previous: HashMap<ChunkKey, ChunkData>,
    decoders: &DecoderPool,
    layouts: &[ChunkLayout],
) -> Result<HashMap<ChunkKey, ChunkData>, Box<dyn std::error::Error>> {
    let mut chunk_map = previous;
    chunk_map.retain(|key, _| needed_chunks.contains(key));

    let mut missing: Vec<ChunkKey> = needed_chunks
        .iter()
        .filter(|key| !chunk_map.contains_key(key))
        .copied()
        .collect();
    missing.sort_unstable_by_key(|key| (key.source_idx, key.chunk_idx));

    // Each run is read with one decoder, in the order of the file. There are more runs than
    // threads to balance the load, but not one per chunk, because strips can be very small.
    let max_run_len = missing
        .len()
        .div_ceil(rayon::current_num_threads() * 8)
        .max(1);
    let runs: Vec<&[ChunkKey]> = missing
        .chunk_by(|a, b| a.source_idx == b.source_idx)
        .flat_map(|keys| keys.chunks(max_run_len))
        .collect();

    let chunks = runs
        .into_par_iter()
        .map(|run| read_run(run, decoders, layouts).map_err(|e| e.to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    chunk_map.extend(missing.into_iter().zip(chunks.into_iter().flatten()));
    Ok(chunk_map)
}

/// Read chunks of a single source in the given order.
fn read_run(
    run: &[ChunkKey],
    decoders: &DecoderPool,
    layouts: &[ChunkLayout],
) -> Result<Vec<ChunkData>, Box<dyn std::error::Error>> {
    let source_idx = run[0].source_idx;
    decoders.with_decoder(source_idx, |decoder| {
        run.iter()
            .map(|key| {
                let chunk_idx = key.chunk_idx;
                read_chunk(decoder, &layouts[source_idx], chunk_idx).map_err(|e| {
                    let path = decoders.path(source_idx).display();
                    format!("{path}: failed to read chunk {chunk_idx}: {e}").into()
                })
            })
            .collect()
    })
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

fn source_parts(sources: &[SourceSpec]) -> Result<Vec<SourcePart>, Box<dyn std::error::Error>> {
    let mut parts = Vec::with_capacity(sources.len());
    for (source_idx, source) in sources.iter().enumerate() {
        let bounds = source_bounds_merc(&source.georef, source.width, source.height)?;
        let pixel_width = pixel_width_merc(&source.georef, source.width, source.height)?;
        let wraps = source.georef.source_crs.wraps_longitudes();
        parts.extend(
            SourcePart::split(source_idx, bounds, pixel_width).map(|part| SourcePart {
                x_shift: if wraps { 0.0 } else { part.x_shift },
                ..part
            }),
        );
    }
    Ok(parts)
}

/// Zoom level at which one tile is large enough for the extent of the sources.
///
/// `y` can be far outside of the world near the poles, where there are no tiles.
fn base_zoom(width: f64, min_y: f64, max_y: f64) -> u8 {
    let clamp = |y: f64| y.clamp(-ORIGIN_SHIFT, ORIGIN_SHIFT);
    zoom_for_tile_size(width.max(clamp(max_y) - clamp(min_y)))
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
    let (decoders, layouts) = open_sources(&source_paths)?;

    let source_specs: Vec<SourceSpec> = sources_meta
        .into_iter()
        .zip(layouts.iter().cloned())
        .map(|(meta, layout)| SourceSpec::from_meta(meta, layout))
        .collect();

    let source_parts = source_parts(&source_specs)?;

    // Bounds of the tiles: the whole width of the world if a source crosses the antimeridian.
    let bounds = source_parts
        .iter()
        .map(|part| part.bounds)
        .fold(Bounds::EMPTY, Bounds::union);
    // Unlike the bounds, this can cross the antimeridian.
    let (west, east) = smallest_arc(source_parts.iter().map(|part| part.bounds));

    let auto_min_zoom = base_zoom(east - west, bounds.min_y, bounds.max_y);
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

    let (min_lon, min_lat) = web_mercator_to_lonlat(bounds.min_x, bounds.min_y);
    let (max_lon, max_lat) = web_mercator_to_lonlat(bounds.max_x, bounds.max_y);

    let center_x = (west + east) / 2.0;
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
        let (_, y_min) = webmerc_to_tile(bounds.min_x, bounds.max_y, z);
        let (_, y_max) = webmerc_to_tile(bounds.max_x, bounds.min_y, z);
        let columns = tile_columns(&source_parts, z);

        let tile_capacity = columns.len() * (y_max - y_min + 1) as usize;
        jobs.reserve(tile_capacity);
        for y in y_min..=y_max {
            for &x in &columns {
                let tile = tile_bounds_webmerc(z, x, y);
                let intersects_any = source_parts
                    .iter()
                    .any(|part| part.bounds.intersects(&tile));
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
    //   Phase 1 (rayon thread pool): Compute which TIFF chunks each tile needs
    //   Phase 2 (rayon thread pool): Read + decompress + normalize all needed chunks, except
    //     for the ones left from the previous batch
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
    let mut chunk_map = HashMap::new();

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

        // Phase 2: Read all needed chunks that the previous batch didn't have (rayon).
        chunk_map = read_chunks(&batch_chunks, chunk_map, &decoders, &layouts)?;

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

/// Check that all source TIFFs are supported and compute their chunk layouts.
fn open_sources(
    paths: &[PathBuf],
) -> Result<(DecoderPool, Vec<ChunkLayout>), Box<dyn std::error::Error>> {
    let decoders = DecoderPool::new(paths.to_vec());
    let layouts = paths
        .iter()
        .enumerate()
        .map(|(source_idx, path)| {
            decoders.with_decoder(source_idx, |decoder| read_layout(decoder, path))
        })
        .collect::<Result<_, _>>()?;
    Ok((decoders, layouts))
}

/// Compute the chunk layout of a source, or return an error if it is not supported.
fn read_layout(
    decoder: &mut SourceDecoder,
    path: &Path,
) -> Result<ChunkLayout, Box<dyn std::error::Error>> {
    let layout = ChunkLayout::from_decoder(decoder).map_err(|e| {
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
        .and_then(|_| check_ycbcr_support(decoder))
        .map_err(|e| {
            format!(
                "{0}: unsupported pixel format: {e}. Convert it to RGB, e.g. `gdal_translate -co TILED=YES -co COMPRESS=DEFLATE {0} <output>`",
                path.display()
            )
        })?;

    Ok(layout)
}

#[cfg(test)]
mod tests {
    use super::render::pixel_step_denom;
    use super::source::TAG_YCBCR_COEFFICIENTS;
    use super::*;
    use crate::resample::{Crs, GeoTransform, Pt, WORLD_WIDTH};
    use tiff::encoder::{Rational, TiffEncoder, colortype};
    use tiff::tags::Tag;

    /// 1° of longitude in Web Mercator metres.
    const DEGREE: f64 = WORLD_WIDTH / 360.0;

    /// Bounds in Web Mercator between two longitudes.
    fn lon_bounds(west: f64, east: f64) -> Bounds {
        Bounds {
            min_x: west * DEGREE,
            min_y: -1.0,
            max_x: east * DEGREE,
            max_y: 1.0,
        }
    }

    #[test]
    fn base_zoom_ignores_the_height_beyond_the_tiles() {
        assert_eq!(base_zoom(20.0 * DEGREE, 0.0, 10.0 * DEGREE), 4);
        assert_eq!(base_zoom(180.0 * DEGREE, 90.0 * DEGREE, 1e9), 1);
        assert_eq!(base_zoom(90.0 * DEGREE, -1e9, -90.0 * DEGREE), 2);
        assert_eq!(base_zoom(20.0 * DEGREE, -1e9, 1e9), 0);
    }

    /// Parts of a raster as `(offset, west, east)` in degrees.
    fn split_lon(west: f64, east: f64, width: usize) -> Vec<(f64, f64, f64)> {
        let deg = |x: f64| (x / WORLD_WIDTH * 360.0 * 1e6).round() / 1e6;
        let bounds = lon_bounds(west, east);
        SourcePart::split(0, bounds, (bounds.max_x - bounds.min_x) / width as f64)
            .map(|p| (deg(p.x_shift), deg(p.bounds.min_x), deg(p.bounds.max_x)))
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
        let mut parts = SourcePart::split(0, lon_bounds(2.0, 362.0), WORLD_WIDTH / 36.0);
        let tile = tile_bounds_webmerc(2, 1, 1);
        assert!(parts.all(|part| part.reaches(&tile)));
    }

    #[test]
    fn tile_columns_between_parts_are_left_out() {
        let parts = |ranges: &[(f64, f64)]| -> Vec<_> {
            ranges
                .iter()
                .flat_map(|&(west, east)| SourcePart::split(0, lon_bounds(west, east), 1.0))
                .collect()
        };
        let columns = |parts: &[_], z| Vec::from_iter(tile_columns(parts, z));
        let crossing = parts(&[(170.0, 190.0)]);
        assert_eq!(columns(&crossing, 0), [0]);
        assert_eq!(columns(&crossing, 6), [0, 1, 62, 63]);
        let overlapping = parts(&[(100.0, 140.0), (-100.0, 10.0), (-90.0, -80.0), (0.0, 20.0)]);
        assert_eq!(columns(&overlapping, 3), [1, 2, 3, 4, 6, 7]);
    }

    /// Integer raster coordinates of `forward` are pixel corners, as in PixelIsArea.
    fn wgs84_source(forward: GeoTransform, layout: ChunkLayout) -> SourceSpec {
        SourceSpec {
            width: layout.image_width as usize,
            height: layout.image_height as usize,
            georef: Georef {
                source_crs: Crs::parse("EPSG:4326").unwrap(),
                forward: forward.corner_to_center(),
            },
            layout,
        }
    }

    #[test]
    fn rotated_rasters_are_split_by_their_pixel_size() {
        // Rotated by 90°: x depends on the row, 0.1° per pixel
        let part_count = |west, width, height| {
            let forward = GeoTransform::Affine {
                t0: 0.0,
                t1: 0.1,
                t2: west,
                t3: -0.01,
                t4: 0.0,
                t5: 45.0,
            };
            let layout = ChunkLayout {
                image_width: width,
                image_height: height,
                chunk_width: width,
                chunk_height: height,
                chunks_across: 1,
                chunks_down: 1,
                chunk_count: 1,
            };
            source_parts(&[wgs84_source(forward, layout)])
                .unwrap()
                .len()
        };
        // Half a pixel beyond 180°
        assert_eq!(part_count(170.05, 1000, 100), 1);
        // 15 pixels beyond 180°
        assert_eq!(part_count(150.0, 10, 315), 2);
    }

    /// Path of a temporary file. `name` must be unique among the tests.
    fn temp_tiff_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "geotiff_to_pmtiles_{}_{name}.tif",
            std::process::id()
        ))
    }

    /// Keys of all chunks of the first source, in the order of the index.
    fn all_chunk_keys(layout: &ChunkLayout) -> impl Iterator<Item = ChunkKey> {
        (0..layout.chunk_count).map(|chunk_idx| ChunkKey {
            source_idx: 0,
            chunk_idx,
        })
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
        let path = temp_tiff_path(&format!("{name}_{tile:?}_{resampling:?}"));
        TiffEncoder::new(File::create(&path).unwrap())
            .unwrap()
            .write_image::<colortype::RGB8>(width as u32, height as u32, data)
            .unwrap();
        let (decoders, layouts) = open_sources(std::slice::from_ref(&path)).unwrap();

        let spec = SourceSpec {
            width,
            height,
            georef,
            layout: layouts[0].clone(),
        };
        let parts = source_parts(std::slice::from_ref(&spec)).unwrap();
        let (chunks, selected) =
            compute_chunk_requirements(tile, std::slice::from_ref(&spec), &parts, resampling);
        let chunk_map = read_chunks(&chunks, HashMap::new(), &decoders, &layouts).unwrap();
        std::fs::remove_file(path).unwrap();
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
        let georef = Georef::north_up("EPSG:4326", (west as f64, 85.0), (10.0, 10.0));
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
                        if got.iter().zip(expected).all(|(a, b)| a.abs_diff(*b) <= 1) {
                            continue;
                        }
                        // Near the ends, the resampling differs: bilinear weights are
                        // renormalized there.
                        let u = (i % TILE_SIZE) as f64 / pixel_step_denom();
                        let lon = (f64::from(tile.1) + u) * 360.0 / f64::from(1 << tile.0) - 180.0;
                        let from_end = |end: f64| {
                            let d = (lon - end).rem_euclid(360.0);
                            d.min(360.0 - d)
                        };
                        let near_end = from_end(180.0) <= 15.0 || from_end(west as f64) <= 15.0;
                        assert!(
                            near_end && got[3] == 255,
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
        let georef = || Georef::north_up(crs, (upper_left.x, upper_left.y), (scale, scale));
        let data: Vec<u8> = (0..100)
            .flat_map(|y| (0..100).flat_map(move |x| [x * 2, y * 2, 100]))
            .collect();
        let Georef {
            source_crs,
            forward,
            ..
        } = georef();
        let inverse = forward.invert().unwrap();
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
                let p = source_crs
                    .web_mercator_to_crs(x, y)
                    .map(|(x, y)| inverse.apply(Pt { x, y }))
                    .map_or((f64::NAN, f64::NAN), |p| (p.x, p.y));
                let is_within = |min, max| (min..max).contains(&p.0) && (min..max).contains(&p.1);
                if is_within(2.0, 97.0) {
                    compared += 1;
                    let is_close = (f64::from(got[0]) - p.0 * 2.0).abs() <= 1.5
                        && (f64::from(got[1]) - p.1 * 2.0).abs() <= 1.5;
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
        let upper_left = Pt {
            x: 20.0 * DEGREE,
            y: 10.0 * DEGREE,
        };
        check_projected_raster(
            "EPSG:3832",
            upper_left,
            0.2 * DEGREE,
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
            georef: Georef::north_up(crs, (west, 50.0 * scale), (scale, scale)),
            layout: ChunkLayout {
                image_width: 100,
                image_height: 100,
                chunk_width: 100,
                chunk_height: 100,
                chunks_across: 1,
                chunks_down: 1,
                chunk_count: 1,
            },
        };
        for (spec, expected) in [
            (spec("EPSG:3832", 20.0 * DEGREE, 0.2 * DEGREE), 1),
            (spec("EPSG:3857", 170.0 * DEGREE, 0.2 * DEGREE), 2),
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
        let path = temp_tiff_path(name);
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
        let (decoders, layouts) = open_sources(&[path]).unwrap();
        let keys: Vec<_> = all_chunk_keys(&layouts[0]).collect();
        let needed = keys.iter().copied().collect();
        let mut chunks = read_chunks(&needed, HashMap::new(), &decoders, &layouts).unwrap();
        keys.iter().map(|k| chunks.remove(k).unwrap()).collect()
    }

    #[test]
    fn read_chunks_returns_each_chunk_under_its_key() {
        // Chunks of one row. The colors tell the file and the row.
        let rasters = [0, 100].map(|blue| {
            DegreeRaster::new(
                &format!("keys_{blue}"),
                false,
                (0.0, 80.0),
                (3, 160),
                |_, y| [y as u8, 0, blue],
            )
        });
        let paths = rasters.each_ref().map(|raster| raster.0.clone());
        let (decoders, layouts) = open_sources(&paths).unwrap();
        // Not all rows, and with gaps
        let needed: HashSet<_> = (0..2)
            .flat_map(|source_idx| {
                all_chunk_keys(&layouts[source_idx]).map(move |key| ChunkKey { source_idx, ..key })
            })
            .filter(|key| key.chunk_idx % 7 != 3)
            .collect();
        assert_eq!(needed.len(), 2 * (160 - 23));

        let chunks = read_chunks(&needed, HashMap::new(), &decoders, &layouts).unwrap();
        assert_eq!(chunks.len(), needed.len());
        for key in &needed {
            let expected = [key.chunk_idx as u8, 0, key.source_idx as u8 * 100].repeat(3);
            assert_eq!(chunks[key].data, expected, "{key:?}");
        }
    }

    #[test]
    fn read_chunks_reuses_the_previous_batch() {
        let raster = DegreeRaster::new("reuse", false, (0.0, 2.0), (1, 4), |_, y| [y as u8; 3]);
        let (decoders, layouts) = open_sources(std::slice::from_ref(&raster.0)).unwrap();
        let key = |chunk_idx| ChunkKey {
            source_idx: 0,
            chunk_idx,
        };
        // Different from the file, to see which chunks are read from it
        let previous = [0, 1].map(|chunk_idx| {
            let chunk = ChunkData {
                width: 1,
                height: 1,
                stride: 3,
                data: vec![200; 3],
            };
            (key(chunk_idx), chunk)
        });
        let needed = HashSet::from([key(1), key(2)]);

        let chunks = read_chunks(&needed, previous.into(), &decoders, &layouts).unwrap();
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[&key(1)].data, [200; 3]);
        assert_eq!(chunks[&key(2)].data, [2; 3]);
    }

    #[test]
    fn read_chunks_fails_with_the_path_of_a_broken_file() {
        let raster = DegreeRaster::new("broken", false, (0.0, 2.0), (1, 4), |_, _| [0; 3]);
        let (decoders, layouts) = open_sources(std::slice::from_ref(&raster.0)).unwrap();
        let needed = all_chunk_keys(&layouts[0]).collect();
        std::fs::write(&raster.0, []).unwrap();

        let err = read_chunks(&needed, HashMap::new(), &decoders, &layouts)
            .err()
            .unwrap()
            .to_string();
        assert!(err.starts_with(&raster.0.display().to_string()), "{err}");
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

    /// A georeferenced RGB TIFF of 1 degree per pixel in EPSG:4326, one row per chunk. Its
    /// upper-left corner is at `origin` for both raster types. Removed when dropped.
    struct DegreeRaster(PathBuf);

    impl DegreeRaster {
        fn new(
            name: &str,
            is_point: bool,
            origin: (f64, f64),
            size: (u32, u32),
            pixel: impl Fn(u32, u32) -> [u8; 3],
        ) -> Self {
            let path = temp_tiff_path(&format!("{name}_{is_point}"));
            let mut encoder = TiffEncoder::new(File::create(&path).unwrap()).unwrap();
            let mut image = encoder
                .new_image::<colortype::RGB8>(size.0, size.1)
                .unwrap();
            image.rows_per_strip(1).unwrap();
            // The tie point (0, 0) is the corner of the first pixel for PixelIsArea and its
            // center for PixelIsPoint.
            let (shift, raster_type) = if is_point { (0.5, 2) } else { (0.0, 1) };
            let tie_point = [0.0, 0.0, 0.0, origin.0 + shift, origin.1 - shift, 0.0];
            let geokeys: [[u16; 4]; 4] = [
                [1, 1, 0, 3],
                [1024, 0, 1, 2],
                [1025, 0, 1, raster_type],
                [2048, 0, 1, 4326],
            ];
            let tags = image.encoder();
            tags.write_tag(Tag::ModelPixelScaleTag, &[1.0, 1.0, 0.0][..])
                .unwrap();
            tags.write_tag(Tag::ModelTiepointTag, &tie_point[..])
                .unwrap();
            tags.write_tag(Tag::GeoKeyDirectoryTag, geokeys.as_flattened())
                .unwrap();
            let data: Vec<u8> = (0..size.1)
                .flat_map(|y| (0..size.0).map(move |x| (x, y)))
                .flat_map(|(x, y)| pixel(x, y))
                .collect();
            image.write_data(&data).unwrap();
            Self(path)
        }

        /// Render a tile as RGBA. Load only the chunks it needs, or all if `all_chunks`.
        fn render(
            &self,
            tile: (u8, u32, u32),
            resampling: Resampling,
            all_chunks: bool,
        ) -> Vec<u8> {
            let meta = crate::resample::read_source_metadata(self.0.clone(), None).unwrap();
            let (decoders, layouts) = open_sources(std::slice::from_ref(&self.0)).unwrap();
            let specs = [SourceSpec::from_meta(meta, layouts[0].clone())];
            let parts = source_parts(&specs).unwrap();
            let (mut chunks, selected) =
                compute_chunk_requirements(tile, &specs, &parts, resampling);
            if all_chunks {
                chunks = all_chunk_keys(&layouts[0]).collect();
            }
            let chunk_map = read_chunks(&chunks, HashMap::new(), &decoders, &layouts).unwrap();
            let mut samplers = make_samplers(&specs);
            let mut out = Vec::new();
            render_tile_chunked(
                &mut samplers,
                &selected,
                resampling,
                None,
                &chunk_map,
                &mut out,
            )
            .unwrap();
            out
        }
    }

    impl Drop for DegreeRaster {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn edges_are_rendered_in_place_for_both_raster_types() {
        // Red is 0 west of 15E and 255 east of it; green is 0 north of 10N and 255 south of it.
        let pixel = |x, y| [255 * u8::from(x >= 15), 255 * u8::from(y >= 10), 0];
        // 11.25E..22.5E, 0N..11.2N
        let (z, x, y) = (5, 17, 15);
        let bounds = tile_bounds_webmerc(z, x, y);
        let px_size = (bounds.ur.x - bounds.ul.x) / render::pixel_step_denom();
        // The raster type matters only for the mapping, which all methods share.
        for (is_point, resamplings) in [
            (
                false,
                &[
                    Resampling::Nearest,
                    Resampling::Bilinear,
                    Resampling::Average,
                ][..],
            ),
            (true, &[Resampling::Nearest][..]),
        ] {
            let raster = DegreeRaster::new("edges", is_point, (0.0, 20.0), (30, 20), pixel);
            for &resampling in resamplings {
                let out = raster.render((z, x, y), resampling, false);
                assert!(
                    out == raster.render((z, x, y), resampling, true),
                    "is_point={is_point} {resampling:?}: a chunk is missing"
                );
                // First column and row on the other side of the edges
                let col = (0..TILE_SIZE).find(|i| out[i * 4] >= 128).unwrap();
                let row = (0..TILE_SIZE)
                    .find(|j| out[j * TILE_SIZE * 4 + 1] >= 128)
                    .unwrap();
                let x = bounds.ul.x + (col as f64 - 0.5) * px_size;
                let y = bounds.ul.y - (row as f64 - 0.5) * px_size;
                let (lon, lat) = web_mercator_to_lonlat(x, y);
                // About 1 output pixel. The reprojection error is up to 0.125 of it.
                assert!(
                    (lon - 15.0).abs() < 0.02 && (lat - 10.0).abs() < 0.02,
                    "is_point={is_point} {resampling:?}: edges at {lon}, {lat}"
                );
            }
        }
    }

    #[test]
    fn nearest_has_no_gap_on_the_edges_of_a_raster() {
        // The outermost output pixels are exactly on the edges of the raster, except for the
        // ones at 85N and 85S. Only nearest can miss them, because the other methods read the
        // pixels on both sides.
        for is_point in [false, true] {
            for (origin, tile) in [((-180.0, 90.0), (1, 0, 0)), ((0.0, 0.0), (1, 1, 1))] {
                let raster =
                    DegreeRaster::new("quadrant", is_point, origin, (180, 90), |_, _| [255; 3]);
                let out = raster.render(tile, Resampling::Nearest, false);
                let gaps = out
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .filter(|px| px[3] == 0)
                    .count();
                assert_eq!(gaps, 0, "is_point={is_point} {tile:?}");
            }
        }
    }
}
