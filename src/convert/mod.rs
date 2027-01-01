pub(crate) mod cache;
mod render;
mod samples;
mod source;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use pmtiles::{Compression, PmTilesWriter, TileCoord, TileId, TileType};
use rayon::prelude::*;
use tiff::decoder::{Decoder, DecodingSampleType};

use crate::cli::{PngCompression, Resampling, TileFormat};
use crate::resample::{
    Bounds, Georef, MAX_REPROJECTION_ERROR_PX, NoDataSpec, ORIGIN_SHIFT, SourceMetadata,
    TAG_PLANAR_CONFIGURATION, TILE_SIZE, TileBounds, TileMapping, nearest_x, parse_nodata,
    pixel_width_merc, smallest_arc, source_bounds_merc, tile_bounds_webmerc,
    tile_mapping_in_georef_raster, web_mercator_to_lonlat, webmerc_to_tile, zoom_for_tile_size,
};

use self::cache::{ChunkData, ChunkKey};
use self::render::{render_tile_chunked, source_margin};
pub use self::samples::ValueRange;
use self::samples::{
    SampleConversion, convert_chunk, has_alpha, nodata_for_type, photometric_interpretation,
    read_original_chunk, scan_value_range,
};
use self::source::{ChunkLayout, ChunkedTiffSampler, SourceSampler, check_ycbcr_support};

/// Default batch size for tile processing. Controls memory: each batch pre-loads
/// all needed TIFF chunks before rendering.
const BATCH_SIZE: usize = 256;

#[allow(dead_code)]
pub struct ConvertOptions<'a> {
    pub src_crs: Option<&'a str>,
    pub nodata: Option<&'a str>,
    pub range: Option<ValueRange>,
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

/// Read and decompress needed TIFF chunks synchronously via the tiff crate.
fn read_chunks(
    needed_chunks: &HashSet<ChunkKey>,
    decoders: &mut [Decoder<BufReader<File>>],
    layouts: &[ChunkLayout],
    conversion: &SampleConversion,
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
        let photometric = photometric_interpretation(decoder)?;
        let has_alpha = has_alpha(decoder);

        for &chunk_idx in chunk_indices.iter() {
            let chunk = read_original_chunk(decoder, chunk_idx, photometric)?;
            let (width, height) = layout.chunk_data_dimensions(chunk_idx);
            let size = (width as usize, height as usize);
            chunk_map.insert(
                ChunkKey {
                    source_idx: *source_idx,
                    chunk_idx,
                },
                convert_chunk(chunk, size, photometric, has_alpha, conversion),
            );
        }
    }

    Ok(chunk_map)
}

/// Choose the nodata value: `cli_nodata` if provided, otherwise the one of the GDAL_NODATA tags
/// (only when all sources agree on a single value).
///
/// `sources` are the tag and the sample type of each source.
fn resolve_nodata<'a>(
    cli_nodata: Option<NoDataSpec>,
    sources: impl Iterator<Item = (Option<&'a str>, DecodingSampleType)> + Clone,
) -> Result<Option<NoDataSpec>, Box<dyn std::error::Error>> {
    if let Some(nodata) = cli_nodata {
        if !sources
            .clone()
            .any(|(_, sample_type)| nodata_for_type(nodata, sample_type).is_some())
        {
            return Err("--nodata does not fit the sample type of any input file".into());
        }
        return Ok(Some(nodata));
    }

    let mut resolved = None;
    for (tag, sample_type) in sources {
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
fn resolve_range(
    cli_range: Option<ValueRange>,
    paths: &[PathBuf],
    layouts: &[ChunkLayout],
    sample_types: &[DecodingSampleType],
    nodata: Option<NoDataSpec>,
) -> Result<ValueRange, Box<dyn std::error::Error>> {
    let scaled: Vec<(&Path, &ChunkLayout)> = paths
        .iter()
        .zip(layouts)
        .zip(sample_types)
        .filter(|(_, sample_type)| **sample_type != DecodingSampleType::U8)
        .map(|((path, layout), _)| (path.as_path(), layout))
        .collect();
    if let Some(range) = cli_range {
        if scaled.len() < paths.len() {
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
        range,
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

    // Open all source TIFFs and compute layouts.
    let source_paths: Vec<_> = sources_meta.iter().map(|m| m.path.clone()).collect();
    let (mut decoders, layouts, sample_types) = open_sources(&source_paths)?;

    let gdal_nodata = sources_meta.iter().map(|meta| meta.gdal_nodata.as_deref());
    let nodata = resolve_nodata(cli_nodata, gdal_nodata.zip(sample_types.iter().copied()))?;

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

    let conversion = SampleConversion {
        nodata,
        range: resolve_range(range, &source_paths, &layouts, &sample_types, nodata)?,
    };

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
    //   Phase 1 (main thread, CPU): Compute which TIFF chunks each tile needs
    //   Phase 2 (main thread, sync I/O): Read + decompress + convert to 8 bits all needed chunks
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
        let chunk_map = read_chunks(&batch_chunks, &mut decoders, &layouts, &conversion)?;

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
                    let rendered =
                        render_tile_chunked(sources, selected, resampling, &chunk_map, rgba_buf);
                    let result = rendered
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

/// Return the sample type, or an error if `read_chunks()` can't handle the pixel format.
fn check_sample_type<R: Read + Seek>(
    decoder: &mut Decoder<R>,
) -> Result<DecodingSampleType, Box<dyn std::error::Error>> {
    let layout = decoder.image_chunk_buffer_layout(0)?;
    check_ycbcr_support(decoder)?;
    Ok(layout.sample_type.ok_or("unknown sample type")?)
}

/// Open all source TIFFs as sync Decoders and get their chunk layouts and sample types.
type SourceDecoders = (
    Vec<Decoder<BufReader<File>>>,
    Vec<ChunkLayout>,
    Vec<DecodingSampleType>,
);

fn open_sources(paths: &[PathBuf]) -> Result<SourceDecoders, Box<dyn std::error::Error>> {
    let mut decoders = Vec::with_capacity(paths.len());
    let mut layouts = Vec::with_capacity(paths.len());
    let mut sample_types = Vec::with_capacity(paths.len());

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
        let sample_type = check_sample_type(&mut decoder).map_err(|e| {
                format!(
                    "{0}: unsupported pixel format: {e}. Convert it to RGB, e.g. `gdal_translate -co TILED=YES -co COMPRESS=DEFLATE {0} <output>`",
                    path.display()
                )
            })?;

        decoders.push(decoder);
        layouts.push(layout);
        sample_types.push(sample_type);
    }

    Ok((decoders, layouts, sample_types))
}

#[cfg(test)]
mod tests {
    use super::render::pixel_step_denom;
    use super::source::TAG_YCBCR_COEFFICIENTS;
    use super::*;
    use crate::resample::{Crs, GeoTransform, Pt, WORLD_WIDTH};
    use tiff::encoder::{Rational, TiffEncoder, TiffValue, colortype};
    use tiff::tags::{PhotometricInterpretation, SampleFormat, Tag};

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

    /// 8-bit samples are used as they are.
    const U8_CONVERSION: SampleConversion = SampleConversion {
        nodata: None,
        range: ValueRange::EMPTY,
    };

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
        let (mut decoders, layouts, _) = open_sources(std::slice::from_ref(&path)).unwrap();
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
        let chunk_map = read_chunks(&chunks, &mut decoders, &layouts, &U8_CONVERSION).unwrap();
        let mut out = Vec::new();
        render_tile_chunked(
            &mut make_samplers(&[spec]),
            &selected,
            resampling,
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
        let (mut decoders, layouts, _) = open_sources(&[path]).unwrap();
        let keys: Vec<_> = all_chunk_keys(&layouts[0]).collect();
        let needed = keys.iter().copied().collect();
        let mut chunks = read_chunks(&needed, &mut decoders, &layouts, &U8_CONVERSION).unwrap();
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

    /// A georeferenced TIFF of 1 degree per pixel in EPSG:4326, one row per chunk. Its
    /// upper-left corner is at `origin` for both raster types. Removed when dropped.
    struct DegreeRaster(PathBuf);

    impl DegreeRaster {
        fn new<C: colortype::ColorType, const N: usize>(
            name: &str,
            is_point: bool,
            origin: (f64, f64),
            size: (u32, u32),
            gdal_nodata: Option<&str>,
            pixel: impl Fn(u32, u32) -> [C::Inner; N],
        ) -> Self
        where
            [C::Inner]: TiffValue,
        {
            let path = temp_tiff_path(&format!("{name}_{is_point}"));
            let mut encoder = TiffEncoder::new(File::create(&path).unwrap()).unwrap();
            let mut image = encoder.new_image::<C>(size.0, size.1).unwrap();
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
            if let Some(nodata) = gdal_nodata {
                tags.write_tag(Tag::GdalNodata, nodata).unwrap();
            }
            let data: Vec<_> = (0..size.1)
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
            let (mut decoders, layouts, _) = open_sources(std::slice::from_ref(&self.0)).unwrap();
            let specs = [SourceSpec::from_meta(meta, layouts[0].clone())];
            let parts = source_parts(&specs).unwrap();
            let (mut chunks, selected) =
                compute_chunk_requirements(tile, &specs, &parts, resampling);
            if all_chunks {
                chunks = all_chunk_keys(&layouts[0]).collect();
            }
            let chunk_map = read_chunks(&chunks, &mut decoders, &layouts, &U8_CONVERSION).unwrap();
            let mut samplers = make_samplers(&specs);
            let mut out = Vec::new();
            render_tile_chunked(&mut samplers, &selected, resampling, &chunk_map, &mut out)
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
            let raster = DegreeRaster::new::<colortype::RGB8, _>(
                "edges",
                is_point,
                (0.0, 20.0),
                (30, 20),
                None,
                pixel,
            );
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
                let raster = DegreeRaster::new::<colortype::RGB8, _>(
                    "quadrant",
                    is_point,
                    origin,
                    (180, 90),
                    None,
                    |_, _| [255; 3],
                );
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

    /// Convert files to one PNG tile with `convert()`, and compare it with `expected`, which
    /// returns the gray value of a source pixel given by its column and row, or `None` if it is
    /// nodata. The files together must have 40x40 pixels from 10E to 50E and from 50N to 10N.
    fn check_converted_tile(
        rasters: &[DegreeRaster],
        nodata: Option<&str>,
        range: Option<&str>,
        expected: impl Fn(u32, u32) -> Option<u8>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // 0E..90E, 0N..66.5N
        let (z, x, y) = (2, 2, 1);
        let input: Vec<_> = rasters
            .iter()
            .map(|raster| raster.0.to_str().unwrap().to_string())
            .collect();
        let output = rasters[0].0.with_extension("pmtiles");
        let options = ConvertOptions {
            src_crs: None,
            nodata,
            range: range.map(|range| range.parse().unwrap()),
            min_zoom: Some(z),
            max_zoom: Some(z),
            resampling: Resampling::Nearest,
            tile_format: TileFormat::Png,
            avif_quality: 1,
            avif_speed: 10,
            png_compression: PngCompression::Fast,
            webp_quality: 1,
        };
        let result = convert(&input, &output, options);
        let archive = std::fs::read(&output);
        let _ = std::fs::remove_file(&output);
        result?;
        let archive = archive?;

        // Fields of the header of PMTiles v3: offset and length of the tiles, and their number
        let [offset, length, count] =
            [56, 64, 72].map(|at| u64::from_le_bytes(*archive[at..].first_chunk().unwrap()));
        assert_eq!(count, 1);
        let png = &archive[offset as usize..][..length as usize];
        let mut reader = png::Decoder::new(std::io::Cursor::new(png)).read_info()?;
        let mut tile = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut tile)?;
        assert_eq!(tile.len(), TILE_SIZE * TILE_SIZE * 4);

        let bounds = tile_bounds_webmerc(z, x, y);
        let px_size = (bounds.ur.x - bounds.ul.x) / pixel_step_denom();
        let mut compared = 0;
        for (i, px) in tile.as_chunks::<4>().0.iter().enumerate() {
            let (lon, lat) = web_mercator_to_lonlat(
                bounds.ul.x + (i % TILE_SIZE) as f64 * px_size,
                bounds.ul.y - (i / TILE_SIZE) as f64 * px_size,
            );
            let (column, row) = (lon - 10.0, 50.0 - lat);
            // Rounding errors matter on the edges of source pixels.
            if [column, row].iter().any(|v| (v - v.round()).abs() < 0.05) {
                continue;
            }
            let is_inside = [column, row].iter().all(|v| (0.0..40.0).contains(v));
            let gray = is_inside
                .then(|| expected(column as u32, row as u32))
                .flatten();
            let expected = gray.map_or([0; 4], |v| [v, v, v, 255]);
            assert_eq!(*px, expected, "column {column}, row {row}");
            compared += usize::from(is_inside);
        }
        assert!(compared > 40_000, "{compared}");
        Ok(())
    }

    #[test]
    fn all_chunks_of_all_files_are_scaled_equally() {
        // Each row is a chunk with its own minimum and maximum. The files are adjacent.
        let value = |x: u32, y: u32| (y * 1000 + x * 20) as u16;
        let rasters = [0, 20].map(|first_row| {
            DegreeRaster::new::<colortype::Gray16, _>(
                &format!("scaled_{first_row}"),
                false,
                (10.0, 50.0 - f64::from(first_row)),
                (40, 20),
                None,
                |x, y| [value(x, y + first_row)],
            )
        });
        for (range, min, max) in [
            (None, 0.0, f64::from(value(39, 39))),
            (Some("10000,20000"), 10000.0, 20000.0),
        ] {
            check_converted_tile(&rasters, None, range, |x, y| {
                let t = (f64::from(value(x, y)) - min) / (max - min);
                Some((t.clamp(0.0, 1.0) * 255.0).round() as u8)
            })
            .unwrap();
        }
    }

    #[test]
    fn nodata_is_matched_by_the_original_value() {
        // 100 to 139 from west to east, and nodata in the north
        let raster = |name, nodata_in_file: f32, tag| {
            DegreeRaster::new::<colortype::Gray32Float, _>(
                name,
                false,
                (10.0, 50.0),
                (40, 40),
                tag,
                move |x, y| {
                    [if y < 10 {
                        nodata_in_file
                    } else {
                        100.0 + x as f32
                    }]
                },
            )
        };
        for (name, nodata_in_file, tag, option) in [
            ("nodata_tag", -9999.0, Some("-9999"), None),
            ("nodata_option", -9999.0, None, Some("-9999")),
            ("nodata_min", f32::MIN, Some("-3.40282347e+38"), None),
            ("nodata_nan", f32::NAN, Some("nan"), None),
        ] {
            let rasters = [raster(name, nodata_in_file, tag)];
            check_converted_tile(&rasters, option, None, |x, y| {
                (y >= 10).then_some((f64::from(x) / 39.0 * 255.0).round() as u8)
            })
            .unwrap();
        }
    }

    #[test]
    fn u8_is_not_scaled() {
        let rasters = [DegreeRaster::new::<colortype::Gray8, _>(
            "u8",
            false,
            (10.0, 50.0),
            (40, 40),
            Some("105"),
            |x, _| [100 + x as u8],
        )];
        for range in [None, Some("0,10")] {
            check_converted_tile(&rasters, None, range, |x, _| {
                (x != 5).then_some(100 + x as u8)
            })
            .unwrap();
        }
        let err = check_converted_tile(&rasters, Some("-9999"), None, |_, _| None).unwrap_err();
        assert!(err.to_string().contains("--nodata"), "{err}");
    }

    /// The color type `C` with the smallest value as white.
    struct MinIsWhite<C>(std::marker::PhantomData<C>);

    impl<C: colortype::ColorType> colortype::ColorType for MinIsWhite<C> {
        type Inner = C::Inner;
        const TIFF_VALUE: PhotometricInterpretation = PhotometricInterpretation::WhiteIsZero;
        const BITS_PER_SAMPLE: &'static [u16] = C::BITS_PER_SAMPLE;
        const SAMPLE_FORMAT: &'static [SampleFormat] = C::SAMPLE_FORMAT;

        fn horizontal_predict(row: &[Self::Inner], result: &mut Vec<Self::Inner>) {
            C::horizontal_predict(row, result);
        }
    }

    /// A raster of 40x40 pixels with `value(x)`, and with `nodata` in the 10 rows in the north.
    fn min_is_white_raster<C: colortype::ColorType>(
        name: &str,
        nodata: C::Inner,
        tag: Option<&str>,
        value: impl Fn(u32) -> C::Inner,
    ) -> DegreeRaster
    where
        C::Inner: Copy,
        [C::Inner]: TiffValue,
    {
        let (origin, size) = ((10.0, 50.0), (40, 40));
        DegreeRaster::new::<MinIsWhite<C>, _>(name, false, origin, size, tag, |x, y| {
            [if y < 10 { nodata } else { value(x) }]
        })
    }

    #[test]
    fn nodata_of_min_is_white_u8_is_the_original_value() {
        let value = |x: u32| x as u8 * 6;
        for (name, nodata, tag, option) in [
            ("white_u8_tag", 255, Some("255"), None),
            ("white_u8_option", 255, None, Some("255")),
        ] {
            let rasters = [min_is_white_raster::<colortype::Gray8>(
                name, nodata, tag, value,
            )];
            check_converted_tile(&rasters, option, None, |x, y| {
                (y >= 10).then_some(255 - value(x))
            })
            .unwrap();
        }

        let rasters = [min_is_white_raster::<colortype::Gray8>(
            "white_u8_none",
            255,
            None,
            value,
        )];
        check_converted_tile(&rasters, None, None, |x, y| {
            Some(if y < 10 { 0 } else { 255 - value(x) })
        })
        .unwrap();
    }

    #[test]
    fn nodata_and_range_of_min_is_white_u16_are_original_values() {
        let value = |x: u32| x as u16 * 15;
        let gray = |v: u16, min: f64, max: f64| {
            let t = (max - f64::from(v)) / (max - min);
            (t.clamp(0.0, 1.0) * 255.0).round() as u8
        };
        for (name, tag, option) in [
            ("white_u16_tag", Some("65535"), None),
            ("white_u16_option", None, Some("65535")),
        ] {
            let rasters = [min_is_white_raster::<colortype::Gray16>(
                name, 65535, tag, value,
            )];
            for (range, min, max) in [(None, 0.0, 585.0), (Some("100,400"), 100.0, 400.0)] {
                check_converted_tile(&rasters, option, range, |x, y| {
                    (y >= 10).then_some(gray(value(x), min, max))
                })
                .unwrap();
            }
        }

        let rasters = [min_is_white_raster::<colortype::Gray16>(
            "white_u16_none",
            65535,
            None,
            value,
        )];
        check_converted_tile(&rasters, None, None, |x, y| {
            let v = if y < 10 { 65535 } else { value(x) };
            Some(gray(v, 0.0, 65535.0))
        })
        .unwrap();
    }

    #[test]
    fn nodata_of_min_is_white_floats_is_the_original_value() {
        for (name, nodata, tag) in [
            ("white_f32", -9999.0, "-9999"),
            // `1 - (1 - v)` is not exactly `v`.
            ("white_f32_rounded", 0.1, "0.1"),
            ("white_f32_min", f32::MIN, "-3.40282347e+38"),
            ("white_f32_nan", f32::NAN, "nan"),
        ] {
            let rasters = [min_is_white_raster::<colortype::Gray32Float>(
                name,
                nodata,
                Some(tag),
                |x| x as f32,
            )];
            check_converted_tile(&rasters, None, None, |x, y| {
                (y >= 10).then_some((f64::from(39 - x) / 39.0 * 255.0).round() as u8)
            })
            .unwrap();
        }
    }

    #[test]
    fn min_is_white_files_share_the_range_with_other_files() {
        // 0 to 390 in the north, 390 to 780 in the south
        let value = |x: u32, y: u32| (x * 10 + if y < 20 { 0 } else { 390 }) as u16;
        let size = (40, 20);
        let rasters = [
            DegreeRaster::new::<MinIsWhite<colortype::Gray16>, _>(
                "mixed_white",
                false,
                (10.0, 50.0),
                size,
                None,
                |x, y| [value(x, y)],
            ),
            DegreeRaster::new::<colortype::Gray16, _>(
                "mixed_black",
                false,
                (10.0, 30.0),
                size,
                None,
                |x, y| [value(x, y + 20)],
            ),
        ];
        check_converted_tile(&rasters, None, None, |x, y| {
            let v = f64::from(value(x, y));
            let distance = if y < 20 { 780.0 - v } else { v };
            Some((distance / 780.0 * 255.0).round() as u8)
        })
        .unwrap();
    }

    #[test]
    fn nodata_tags_must_agree() {
        use DecodingSampleType::{F32, F64, I16, U8};
        let resolve = |tags: &[(&'static str, DecodingSampleType)]| {
            let tags = tags
                .iter()
                .map(|&(tag, sample_type)| (Some(tag), sample_type));
            resolve_nodata(None, tags).map(|nodata| nodata.map(|nodata| nodata.0[0]))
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
