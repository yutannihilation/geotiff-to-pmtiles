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
    Georef, MAX_REPROJECTION_ERROR_PX, NoDataSpec, SourceMetadata, TAG_PLANAR_CONFIGURATION,
    TILE_SIZE, TileMapping, parse_nodata, source_corners_merc_georef, tile_bounds_webmerc,
    tile_mapping_in_georef_raster, web_mercator_to_lonlat, webmerc_to_tile, zoom_for_tile_size,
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
fn compute_chunk_requirements(
    tile: (u8, u32, u32),
    source_specs: &[SourceSpec],
    source_bounds: &[(f64, f64, f64, f64)],
    resampling: Resampling,
) -> (HashSet<ChunkKey>, Vec<(usize, TileMapping)>) {
    let (z, x, y) = tile;
    let bounds = tile_bounds_webmerc(z, x, y);
    let tile_min_x = bounds.ul.x.min(bounds.lr.x);
    let tile_max_x = bounds.ul.x.max(bounds.lr.x);
    let tile_min_y = bounds.ul.y.min(bounds.lr.y);
    let tile_max_y = bounds.ul.y.max(bounds.lr.y);

    let mut needed_chunks = HashSet::new();
    let mut selected_sources = Vec::new();

    for (source_idx, (spec, (smin_x, smin_y, smax_x, smax_y))) in
        source_specs.iter().zip(source_bounds.iter()).enumerate()
    {
        let intersects = !(tile_max_x < *smin_x
            || tile_min_x > *smax_x
            || tile_max_y < *smin_y
            || tile_min_y > *smax_y);
        if !intersects {
            continue;
        }

        let mapping =
            match tile_mapping_in_georef_raster(&spec.georef, &bounds, MAX_REPROJECTION_ERROR_PX) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("warning: z={z} x={x} y={y}: skipping source {source_idx}: {e}");
                    continue;
                }
            };

        // Raster-space bounding box over all control points of the mapping. Pixel centers are
        // at integer coordinates, so after adding the margin it is a range of pixel indices.
        let (mut min_rx, mut min_ry, mut max_rx, mut max_ry) = mapping.bbox();

        // Margin for the pixels the resampling kernel reads around each sample point.
        let (margin_x, margin_y) = source_margin(resampling, &mapping);
        min_rx = (min_rx - margin_x).max(0.0);
        min_ry = (min_ry - margin_y).max(0.0);
        max_rx = (max_rx + margin_x).min(spec.width as f64 - 1.0);
        max_ry = (max_ry + margin_y).min(spec.height as f64 - 1.0);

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

    let mut corners_merc = Vec::new();
    let mut source_bounds = Vec::with_capacity(source_specs.len());
    for source in &source_specs {
        let corners = source_corners_merc_georef(&source.georef, source.width, source.height)?;
        let min_x = corners.iter().map(|p| p.x).fold(f64::INFINITY, f64::min);
        let max_x = corners
            .iter()
            .map(|p| p.x)
            .fold(f64::NEG_INFINITY, f64::max);
        let min_y = corners.iter().map(|p| p.y).fold(f64::INFINITY, f64::min);
        let max_y = corners
            .iter()
            .map(|p| p.y)
            .fold(f64::NEG_INFINITY, f64::max);
        source_bounds.push((min_x, min_y, max_x, max_y));
        corners_merc.extend_from_slice(&corners);
    }

    let min_x_merc = corners_merc
        .iter()
        .map(|p| p.x)
        .fold(f64::INFINITY, f64::min);
    let max_x_merc = corners_merc
        .iter()
        .map(|p| p.x)
        .fold(f64::NEG_INFINITY, f64::max);
    let min_y_merc = corners_merc
        .iter()
        .map(|p| p.y)
        .fold(f64::INFINITY, f64::min);
    let max_y_merc = corners_merc
        .iter()
        .map(|p| p.y)
        .fold(f64::NEG_INFINITY, f64::max);

    let auto_min_zoom = zoom_for_tile_size((max_x_merc - min_x_merc).max(max_y_merc - min_y_merc));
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

    let mut min_lon = f64::INFINITY;
    let mut min_lat = f64::INFINITY;
    let mut max_lon = f64::NEG_INFINITY;
    let mut max_lat = f64::NEG_INFINITY;
    for p in &corners_merc {
        let (lon, lat) = web_mercator_to_lonlat(p.x, p.y);
        min_lon = min_lon.min(lon);
        min_lat = min_lat.min(lat);
        max_lon = max_lon.max(lon);
        max_lat = max_lat.max(lat);
    }

    let center_lon = (min_lon + max_lon) / 2.0;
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
        let (x_min, y_min) = webmerc_to_tile(min_x_merc, max_y_merc, z);
        let (x_max, y_max) = webmerc_to_tile(max_x_merc, min_y_merc, z);

        let tile_capacity = (x_max - x_min + 1) as usize * (y_max - y_min + 1) as usize;
        jobs.reserve(tile_capacity);
        for y in y_min..=y_max {
            for x in x_min..=x_max {
                let bounds = tile_bounds_webmerc(z, x, y);
                let tile_min_x = bounds.ul.x.min(bounds.lr.x);
                let tile_max_x = bounds.ul.x.max(bounds.lr.x);
                let tile_min_y = bounds.ul.y.min(bounds.lr.y);
                let tile_max_y = bounds.ul.y.max(bounds.lr.y);
                let intersects_any =
                    source_bounds
                        .iter()
                        .any(|(smin_x, smin_y, smax_x, smax_y)| {
                            !(tile_max_x < *smin_x
                                || tile_min_x > *smax_x
                                || tile_max_y < *smin_y
                                || tile_min_y > *smax_y)
                        });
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
                    &source_bounds,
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
    use tiff::encoder::{Rational, TiffEncoder, colortype};
    use tiff::tags::Tag;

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
            let path = std::env::temp_dir().join(format!(
                "geotiff_to_pmtiles_{}_{name}_{is_point}.tif",
                std::process::id()
            ));
            let mut encoder = TiffEncoder::new(File::create(&path).unwrap()).unwrap();
            let mut image = encoder
                .new_image::<colortype::RGB8>(size.0, size.1)
                .unwrap();
            image.rows_per_strip(1).unwrap();
            // The tie point (0, 0) is the corner of the first pixel for PixelIsArea and its
            // center for PixelIsPoint.
            let shift = if is_point { 0.5 } else { 0.0 };
            let tie_point = [0.0, 0.0, 0.0, origin.0 + shift, origin.1 - shift, 0.0];
            let raster_type = if is_point { 2 } else { 1 };
            let geokeys: [u16; 16] = [
                [1, 1, 0, 3],
                [1024, 0, 1, 2],
                [1025, 0, 1, raster_type],
                [2048, 0, 1, 4326],
            ]
            .concat()
            .try_into()
            .unwrap();
            let tags = image.encoder();
            tags.write_tag(Tag::ModelPixelScaleTag, &[1.0, 1.0, 0.0][..])
                .unwrap();
            tags.write_tag(Tag::ModelTiepointTag, &tie_point[..])
                .unwrap();
            tags.write_tag(Tag::GeoKeyDirectoryTag, &geokeys[..])
                .unwrap();
            let data: Vec<u8> = (0..size.1)
                .flat_map(|y| (0..size.0).map(move |x| (x, y)))
                .flat_map(|(x, y)| pixel(x, y))
                .collect();
            image.write_data(&data).unwrap();
            Self(path)
        }

        /// Render a tile as RGBA, and check that all chunks it needs were requested.
        fn render(&self, tile: (u8, u32, u32), resampling: Resampling) -> Vec<u8> {
            let input = [self.0.to_str().unwrap().to_string()];
            let meta = crate::resample::load_source_metadata(&input, None)
                .unwrap()
                .remove(0);
            let (mut decoders, layouts) = open_sources(std::slice::from_ref(&self.0)).unwrap();
            let specs = [SourceSpec::from_meta(meta, layouts[0].clone())];
            let everywhere = [(
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
                f64::INFINITY,
                f64::INFINITY,
            )];
            let (needed, selected) =
                compute_chunk_requirements(tile, &specs, &everywhere, resampling);
            let all = (0..layouts[0].chunk_count)
                .map(|chunk_idx| ChunkKey {
                    source_idx: 0,
                    chunk_idx,
                })
                .collect();
            let [out, out_all] = [needed, all].map(|keys| {
                let chunks = read_chunks(&keys, &mut decoders, &layouts).unwrap();
                let mut samplers = make_samplers(&specs);
                let mut out = Vec::new();
                render_tile_chunked(
                    &mut samplers,
                    &selected,
                    resampling,
                    None,
                    &chunks,
                    &mut out,
                )
                .unwrap();
                out
            });
            assert!(
                out == out_all,
                "{resampling:?} {tile:?}: a chunk is missing"
            );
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
        let pixel = |x, y| {
            [
                if x < 15 { 0 } else { 255 },
                if y < 10 { 0 } else { 255 },
                0,
            ]
        };
        // 11.25E..22.5E, 0N..11.2N
        let tile = (5, 17, 15);
        let bounds = tile_bounds_webmerc(5, 17, 15);
        let px_size = (bounds.ur.x - bounds.ul.x) / (TILE_SIZE as f64 - 1.0);
        for is_point in [false, true] {
            let raster = DegreeRaster::new("edges", is_point, (0.0, 20.0), (30, 20), pixel);
            for resampling in [
                Resampling::Nearest,
                Resampling::Bilinear,
                Resampling::Average,
            ] {
                let out = raster.render(tile, resampling);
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
    fn world_raster_has_no_gap_at_the_antimeridian() {
        // The first column of output pixels is exactly on the edge of the raster. Only nearest
        // can miss it, because the other methods read the pixels on both sides.
        for is_point in [false, true] {
            let raster =
                DegreeRaster::new("world", is_point, (-180.0, 90.0), (360, 180), |_, _| {
                    [255; 3]
                });
            for tile in [(0, 0, 0), (3, 0, 2)] {
                let out = raster.render(tile, Resampling::Nearest);
                let gaps = (0..TILE_SIZE)
                    .filter(|j| out[j * TILE_SIZE * 4 + 3] == 0)
                    .count();
                assert_eq!(gaps, 0, "is_point={is_point} {tile:?}");
            }
        }
    }
}
