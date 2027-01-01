pub(crate) mod cache;
mod decoders;
mod render;
mod samples;
mod source;

use std::collections::{BTreeSet, HashSet};
use std::fs::File;
use std::ops::Range;
use std::path::PathBuf;

use pmtiles::{Compression, PmTilesWriter, TileCoord, TileId, TileType};
use rayon::prelude::*;
use tiff::decoder::ChunkType;
use tiff::tags::Tag;

use crate::cli::{PngCompression, Resampling, TileFormat};
use crate::resample::{
    Bounds, Georef, MAX_REPROJECTION_ERROR_PX, ORIGIN_SHIFT, SourceMetadata,
    TAG_PLANAR_CONFIGURATION, TILE_SIZE, TileBounds, TileMapping, nearest_x, parse_nodata,
    pixel_width_merc, smallest_arc, source_bounds_merc, tile_bounds_webmerc,
    tile_mapping_in_georef_raster, web_mercator_to_lonlat, webmerc_to_tile, zoom_for_tile_size,
};

use self::cache::{ChunkKey, ChunkMap};
use self::decoders::{DecoderPool, SourceDecoder};
use self::render::{render_tile_chunked, source_margin};
pub use self::samples::ValueRange;
use self::samples::{SampleFormat, convert_chunk, resolve_nodata, resolve_range};
use self::source::{ChunkLayout, ChunkedTiffSampler, SourceFile, SourceSampler};

/// Tiles are written after each window of this many tiles. Controls memory: the encoded tiles of a
/// window are kept until all of them are rendered. A window is rendered in one or more batches.
const WINDOW_TILES: usize = 256;

/// Maximum number of source pixels decoded for a batch, unless a single tile needs more.
/// Controls memory: all TIFF chunks that a batch needs are decoded before rendering. At low zoom
/// levels, `WINDOW_TILES` tiles can cover the whole input. A decoded pixel takes 1 byte (gray)
/// to 5 bytes (RGBA with nodata), or more for 8-bit files with more bands.
const MAX_BATCH_PIXELS: u64 = 1 << 26;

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

/// Split consecutive tiles into batches that need at most `max_pixels` source pixels each, or
/// more if a single tile does. `tile_chunks` are the chunks that each tile needs.
///
/// Returns the tiles and the chunks of each batch.
fn split_batches(
    tile_chunks: Vec<HashSet<ChunkKey>>,
    chunk_pixels: impl Fn(&ChunkKey) -> u64,
    max_pixels: u64,
) -> Vec<(Range<usize>, HashSet<ChunkKey>)> {
    let tile_count = tile_chunks.len();
    let mut batches = Vec::new();
    let mut start = 0;
    let mut batch_chunks = HashSet::new();
    let mut batch_pixels = 0;
    for (i, chunks) in tile_chunks.into_iter().enumerate() {
        let added: u64 = chunks.difference(&batch_chunks).map(&chunk_pixels).sum();
        if i > start && added > 0 && batch_pixels + added > max_pixels {
            batches.push((start..i, std::mem::take(&mut batch_chunks)));
            start = i;
            batch_pixels = chunks.iter().map(&chunk_pixels).sum();
        } else {
            batch_pixels += added;
        }
        batch_chunks.extend(chunks);
    }
    if start < tile_count {
        batches.push((start..tile_count, batch_chunks));
    }
    batches
}

/// Read and decompress the needed TIFF chunks in parallel.
///
/// Chunks in `previous`, the result for the previous batch, are reused. The ones that are
/// no longer needed are dropped first, so that both batches are never in memory at once.
fn read_chunks(
    needed_chunks: &HashSet<ChunkKey>,
    previous: ChunkMap,
    decoders: &DecoderPool,
    sources: &[SourceFile],
    range: ValueRange,
) -> Result<ChunkMap, Box<dyn std::error::Error>> {
    let mut chunk_map = previous;
    chunk_map.retain(|key| needed_chunks.contains(key));

    let mut missing: Vec<ChunkKey> = needed_chunks
        .iter()
        .filter(|key| chunk_map.get(key).is_none())
        .copied()
        .collect();
    missing.sort_unstable_by_key(|key| (key.source_idx, key.chunk_idx));

    let chunks = decoders.map_chunks(&missing, |decoder, key| {
        let SourceFile { format, nodata, .. } = &sources[key.source_idx];
        let (chunk, size) = format.read_chunk(decoder, key.chunk_idx)?;
        Ok(convert_chunk(chunk, size, format, *nodata, range))
    })?;
    chunk_map.extend(missing.into_iter().zip(chunks));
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
    let (decoders, mut sources) = open_sources(source_paths)?;

    let nodata_tags: Vec<_> = sources_meta
        .iter()
        .zip(&sources)
        .map(|(meta, source)| (meta.gdal_nodata.as_deref(), source.format.sample_type))
        .collect();
    let nodata = resolve_nodata(cli_nodata, &nodata_tags)?;
    for (source, nodata) in sources.iter_mut().zip(nodata) {
        source.nodata = nodata;
    }

    let source_specs: Vec<SourceSpec> = sources_meta
        .into_iter()
        .zip(&sources)
        .map(|(meta, source)| SourceSpec::from_meta(meta, source.layout.clone()))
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

    let range = resolve_range(range, &sources, &decoders)?;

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
    let mut tiles = Vec::<TileCoord>::new();

    for z in min_zoom..=max_zoom {
        let (_, y_min) = webmerc_to_tile(bounds.min_x, bounds.max_y, z);
        let (_, y_max) = webmerc_to_tile(bounds.max_x, bounds.min_y, z);
        let columns = tile_columns(&source_parts, z);

        let tile_capacity = columns.len() * (y_max - y_min + 1) as usize;
        tiles.reserve(tile_capacity);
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
                tiles.push(TileCoord::new(z, x, y)?);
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

    let total_tiles = tiles.len();
    println!("rendering {} tile(s) [0%]", total_tiles);

    // Write in ascending tile_id order, which PMTiles needs for clustered output. It is a Hilbert
    // curve within each zoom level, so consecutive tiles are close to each other.
    tiles.sort_by_cached_key(|&tile| TileId::from(tile));

    // --- Batch-based pipeline ---
    //
    //   Phase 1 (rayon thread pool): Compute which TIFF chunks each tile needs, and split the
    //     tiles into batches by the size of these chunks
    //   Phase 2 (rayon thread pool): Read + decompress + convert to 8 bits all needed chunks,
    //     except for the ones left from the previous batch
    //   Phase 3 (rayon thread pool): Render tiles from pre-loaded chunks + encode (AVIF, WebP, or PNG)
    //   Phase 4 (main thread): Write the encoded tiles of the batch to PMTiles

    let avif_encoder = match tile_format {
        TileFormat::Avif => Some(crate::resample::make_avif_encoder(avif_speed, avif_quality)),
        _ => None,
    };
    let encode_tile = |rgba: &[u8]| match tile_format {
        TileFormat::Avif => crate::resample::encode_avif(
            avif_encoder.as_ref().expect("avif_encoder must be set"),
            rgba,
        ),
        TileFormat::Png => {
            let compression = match png_compression {
                PngCompression::Fast => png::Compression::Fast,
                PngCompression::Balanced => png::Compression::Balanced,
                PngCompression::High => png::Compression::High,
            };
            crate::resample::encode_png(rgba, compression)
        }
        TileFormat::WebpLossless => crate::resample::encode_webp(rgba, None),
        TileFormat::WebpLossy => crate::resample::encode_webp(rgba, Some(webp_quality)),
    };
    let mut written = 0usize;
    let mut reported_bucket = 0usize;
    let mut chunk_map = ChunkMap::default();
    let samplers = make_samplers(&source_specs);

    for window in tiles.chunks_mut(WINDOW_TILES) {
        // Render row by row. A strip is as wide as the image, so it would be decoded repeatedly
        // for the batches of this window if they followed the Hilbert curve.
        window.sort_unstable_by_key(|tile| (tile.z(), tile.y(), tile.x()));

        // Phase 1: Compute chunk requirements (rayon), and split the tiles into batches.
        let (tile_chunks, selections): (Vec<_>, Vec<_>) = window
            .par_iter()
            .map(|tile| {
                compute_chunk_requirements(
                    (tile.z(), tile.x(), tile.y()),
                    &source_specs,
                    &source_parts,
                    resampling,
                )
            })
            .unzip();
        let batches = split_batches(
            tile_chunks,
            |key| {
                source_specs[key.source_idx]
                    .layout
                    .chunk_pixels(key.chunk_idx)
            },
            MAX_BATCH_PIXELS,
        );

        let mut encoded_tiles = Vec::with_capacity(window.len());
        for (batch, needed_chunks) in batches {
            // Phase 2: Read all needed chunks that the previous batch didn't have (rayon).
            chunk_map = read_chunks(&needed_chunks, chunk_map, &decoders, &sources, range)?;

            // Phase 3: Render tiles in parallel with rayon. Fully transparent tiles are `None`.
            let encoded: Vec<Option<Vec<u8>>> = selections[batch.clone()]
                .par_iter()
                .map_init(
                    || Vec::with_capacity(TILE_SIZE * TILE_SIZE * 4),
                    |rgba_buf, selected| {
                        render_tile_chunked(&samplers, selected, resampling, &chunk_map, rgba_buf);
                        if rgba_buf.as_chunks::<4>().0.iter().all(|px| px[3] == 0) {
                            Ok(None)
                        } else {
                            encode_tile(rgba_buf)
                                .map(Some)
                                .map_err(|e| format!("tile render/encode failed: {e}"))
                        }
                    },
                )
                .collect::<Result<_, String>>()?;

            encoded_tiles.extend(window[batch].iter().copied().zip(encoded));
        }

        // Phase 4: Write the tiles of this window in order
        encoded_tiles.sort_by_cached_key(|&(tile, _)| TileId::from(tile));
        for (tile, encoded) in encoded_tiles {
            match encoded {
                Some(bytes) => writer.add_tile(tile, &bytes)?,
                None => transparent_by_zoom[(tile.z() - min_zoom) as usize] += 1,
            }
            written += 1;
            let percent = (written * 100) / total_tiles;
            let bucket = percent / 10;
            if bucket > reported_bucket {
                reported_bucket = bucket;
                println!("{percent}% ({written}/{total_tiles})");
            }
        }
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

/// Check that all source TIFFs are supported, and get what is needed to read them, except nodata.
fn open_sources(
    paths: Vec<PathBuf>,
) -> Result<(DecoderPool, Vec<SourceFile>), Box<dyn std::error::Error>> {
    let source_count = paths.len();
    let decoders = DecoderPool::new(paths);
    let sources = (0..source_count)
        .map(|source_idx| decoders.with_decoder(source_idx, read_source))
        .collect::<Result<_, _>>()?;
    Ok((decoders, sources))
}

/// Get the layout and the sample format of a source, or return an error if it is not supported.
fn read_source(decoder: &mut SourceDecoder) -> Result<SourceFile, Box<dyn std::error::Error>> {
    let layout = ChunkLayout::from_decoder(decoder)
        .map_err(|e| format!("unsupported TIFF layout (no valid chunk layout): {e}"))?;

    // Check planar configuration — only chunky is supported
    let planar = decoder
        .get_tag_u32(TAG_PLANAR_CONFIGURATION)
        .ok()
        .map(|v| v as u16)
        .unwrap_or(1);
    if planar == 2 {
        return Err("planar TIFF configuration is not supported".into());
    }

    // The `tiff` crate would decode the start of the file instead of the missing chunks.
    let offsets = decoder.get_tag_u64_vec(match decoder.get_chunk_type() {
        ChunkType::Strip => Tag::StripOffsets,
        ChunkType::Tile => Tag::TileOffsets,
    })?;
    if offsets.contains(&0) {
        return Err("sparse TIFF is not supported. Fill the missing tiles or strips, e.g. `gdal_translate -co TILED=YES -co COMPRESS=DEFLATE <input> <output>`".into());
    }

    // Reject what `read_chunks()` can't handle before the output file is created.
    let format = SampleFormat::from_decoder(decoder).map_err(|e| {
        format!(
            "unsupported pixel format: {e}. Convert it to RGB, e.g. `gdal_translate -co TILED=YES -co COMPRESS=DEFLATE <input> <output>`"
        )
    })?;

    Ok(SourceFile {
        layout,
        format,
        nodata: None,
    })
}

#[cfg(test)]
mod tests {
    use super::cache::ChunkData;
    use super::render::pixel_center;
    use super::source::TAG_YCBCR_COEFFICIENTS;
    use super::*;
    use crate::resample::{Crs, GeoTransform, Pt, WORLD_WIDTH};
    use pmtiles::PmTilesReader;
    use std::num::NonZeroU64;
    use tiff::encoder::{Rational, TiffEncoder, TiffValue, colortype};
    use tiff::tags::{self, PhotometricInterpretation};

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

    #[test]
    fn batches_are_split_by_the_size_of_their_chunks() {
        // A chunk has as many pixels as its index.
        let split = |tiles: &[&[u32]], max_pixels| -> Vec<_> {
            let key = |&chunk_idx| ChunkKey {
                source_idx: 0,
                chunk_idx,
            };
            let tile_chunks = tiles
                .iter()
                .map(|chunks| chunks.iter().map(key).collect())
                .collect();
            split_batches(tile_chunks, |key| key.chunk_idx.into(), max_pixels)
                .into_iter()
                .map(|(tiles, chunks)| {
                    let chunks = BTreeSet::from_iter(chunks.iter().map(|key| key.chunk_idx));
                    (tiles, Vec::from_iter(chunks))
                })
                .collect()
        };
        assert_eq!(split(&[], 10), []);
        // Shared chunks count once per batch, and again in the next one.
        assert_eq!(
            split(&[&[1, 4], &[4, 5], &[1, 5], &[2, 5], &[]], 10),
            [(0..3, vec![1, 4, 5]), (3..5, vec![2, 5])]
        );
        // Tiles that need the same chunks are together even if these exceed the limit.
        assert_eq!(
            split(&[&[11, 12], &[12], &[11, 12], &[1]], 10),
            [(0..3, vec![11, 12]), (3..4, vec![1])]
        );
        // Otherwise, a tile that needs more than the limit is a batch of its own.
        assert_eq!(
            split(&[&[1], &[11, 12], &[2], &[20]], 10),
            [
                (0..1, vec![1]),
                (1..2, vec![11, 12]),
                (2..3, vec![2]),
                (3..4, vec![20])
            ]
        );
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
        let (decoders, sources) = open_sources(vec![path.clone()]).unwrap();

        let spec = SourceSpec {
            width,
            height,
            georef,
            layout: sources[0].layout.clone(),
        };
        let parts = source_parts(std::slice::from_ref(&spec)).unwrap();
        let (chunks, selected) =
            compute_chunk_requirements(tile, std::slice::from_ref(&spec), &parts, resampling);
        let chunk_map = read_chunks(
            &chunks,
            ChunkMap::default(),
            &decoders,
            &sources,
            ValueRange::EMPTY,
        )
        .unwrap();
        std::fs::remove_file(path).unwrap();
        let mut out = Vec::new();
        render_tile_chunked(
            &make_samplers(&[spec]),
            &selected,
            resampling,
            &chunk_map,
            &mut out,
        );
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
                        let u = pixel_center(i % TILE_SIZE);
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
            let size = bounds.ur.x - bounds.ul.x;
            let mut compared = 0;
            // Every 7th pixel is enough and faster.
            for (i, got) in got.as_chunks::<4>().0.iter().enumerate().step_by(7) {
                let (row, column) = (i / TILE_SIZE, i % TILE_SIZE);
                let x = bounds.ul.x + pixel_center(column) * size;
                let y = bounds.ul.y - pixel_center(row) * size;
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
        let (decoders, sources) = open_sources(vec![path]).unwrap();
        let keys: Vec<_> = all_chunk_keys(&sources[0].layout).collect();
        let needed = keys.iter().copied().collect();
        let chunks = read_chunks(
            &needed,
            ChunkMap::default(),
            &decoders,
            &sources,
            ValueRange::EMPTY,
        )
        .unwrap();
        keys.iter()
            .map(|key| chunks.get(key).unwrap().clone())
            .collect()
    }

    #[test]
    fn read_chunks_returns_each_chunk_under_its_key() {
        // Chunks of one row. The colors tell the file and the row.
        let rasters = [0, 100].map(|blue| {
            DegreeRaster::new::<colortype::RGB8, _>(
                &format!("keys_{blue}"),
                false,
                (0.0, 80.0),
                (3, 160),
                None,
                |_, y| [y as u8, 0, blue],
            )
        });
        let paths = rasters.iter().map(|raster| raster.0.clone()).collect();
        let (decoders, sources) = open_sources(paths).unwrap();
        // Not all rows, and with gaps
        let needed: HashSet<_> = (0..2)
            .flat_map(|source_idx| {
                let rows = (0..160).filter(|row| row % 7 != 3);
                rows.map(move |chunk_idx| ChunkKey {
                    source_idx,
                    chunk_idx,
                })
            })
            .collect();
        assert_eq!(needed.len(), 2 * (160 - 23));

        let chunks = read_chunks(
            &needed,
            ChunkMap::default(),
            &decoders,
            &sources,
            ValueRange::EMPTY,
        )
        .unwrap();
        for source_idx in 0..2 {
            for chunk_idx in 0..160 {
                let key = ChunkKey {
                    source_idx,
                    chunk_idx,
                };
                let expected = needed
                    .contains(&key)
                    .then(|| [chunk_idx as u8, 0, source_idx as u8 * 100].repeat(3));
                let data = chunks.get(&key).map(|chunk| chunk.data.clone());
                assert_eq!(data, expected, "{key:?}");
            }
        }
    }

    #[test]
    fn read_chunks_reuses_the_previous_batch() {
        let raster = DegreeRaster::new::<colortype::RGB8, _>(
            "reuse",
            false,
            (0.0, 2.0),
            (1, 4),
            None,
            |_, y| [y as u8; 3],
        );
        let (decoders, sources) = open_sources(vec![raster.0.clone()]).unwrap();
        let key = |chunk_idx| ChunkKey {
            source_idx: 0,
            chunk_idx,
        };
        // Different from the file, to see which chunks are read from it
        let previous = [0, 1].map(|chunk_idx| {
            let chunk = ChunkData {
                width: 1,
                stride: 3,
                data: vec![200; 3],
                nodata_mask: Vec::new(),
            };
            (key(chunk_idx), chunk)
        });
        let needed = HashSet::from([key(1), key(2)]);

        let mut chunk_map = ChunkMap::default();
        chunk_map.extend(previous);
        let chunks =
            read_chunks(&needed, chunk_map, &decoders, &sources, ValueRange::EMPTY).unwrap();
        let data = |chunk_idx| chunks.get(&key(chunk_idx)).map(|chunk| &chunk.data[..]);
        assert_eq!(data(0), None);
        assert_eq!(data(1), Some(&[200; 3][..]));
        assert_eq!(data(2), Some(&[2; 3][..]));
    }

    #[test]
    fn read_chunks_fails_with_the_path_of_a_broken_file() {
        let raster = DegreeRaster::new::<colortype::RGB8, _>(
            "broken",
            false,
            (0.0, 2.0),
            (1, 4),
            None,
            |_, _| [0; 3],
        );
        let (decoders, sources) = open_sources(vec![raster.0.clone()]).unwrap();
        let needed = all_chunk_keys(&sources[0].layout).collect();
        std::fs::write(&raster.0, []).unwrap();

        let err = read_chunks(
            &needed,
            ChunkMap::default(),
            &decoders,
            &sources,
            ValueRange::EMPTY,
        )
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
            assert_eq!((chunk.data.len() / chunk.width, chunk.stride), (16 * 3, 3));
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
                open_sources(vec![path]).err().unwrap().to_string()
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
            let (decoders, sources) = open_sources(vec![self.0.clone()]).unwrap();
            let specs = [SourceSpec::from_meta(meta, sources[0].layout.clone())];
            let parts = source_parts(&specs).unwrap();
            let (mut chunks, selected) =
                compute_chunk_requirements(tile, &specs, &parts, resampling);
            if all_chunks {
                chunks = all_chunk_keys(&sources[0].layout).collect();
            }
            let chunk_map = read_chunks(
                &chunks,
                ChunkMap::default(),
                &decoders,
                &sources,
                ValueRange::EMPTY,
            )
            .unwrap();
            let samplers = make_samplers(&specs);
            let mut out = Vec::new();
            render_tile_chunked(&samplers, &selected, resampling, &chunk_map, &mut out);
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
        let px_size = (bounds.ur.x - bounds.ul.x) / TILE_SIZE as f64;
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
                let x = bounds.ul.x + col as f64 * px_size;
                let y = bounds.ul.y - row as f64 * px_size;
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
        // The edges of the raster are the edges of the tile, except for the ones at 90N and 90S.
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
        let png = convert(&input, &output, options).and_then(|()| {
            let archive = PmTilesReader::new_with_path(&output)?;
            assert_eq!(archive.get_header().n_addressed_tiles(), NonZeroU64::new(1));
            Ok(archive.get_tile(TileCoord::new(z, x, y)?)?)
        });
        let _ = std::fs::remove_file(&output);
        let png = png?.expect("the tile must exist");

        let mut reader = png::Decoder::new(std::io::Cursor::new(png)).read_info()?;
        let mut tile = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut tile)?;
        assert_eq!(tile.len(), TILE_SIZE * TILE_SIZE * 4);

        let bounds = tile_bounds_webmerc(z, x, y);
        let size = bounds.ur.x - bounds.ul.x;
        let mut compared = 0;
        for (i, px) in tile.as_chunks::<4>().0.iter().enumerate() {
            let (lon, lat) = web_mercator_to_lonlat(
                bounds.ul.x + pixel_center(i % TILE_SIZE) * size,
                bounds.ul.y - pixel_center(i / TILE_SIZE) * size,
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

    /// Gray value at `distance` from black in a range of `length`.
    fn gray(distance: f64, length: f64) -> u8 {
        ((distance / length).clamp(0.0, 1.0) * 255.0).round() as u8
    }

    /// A raster of 40x40 pixels with `value(x)`, and with `nodata` in the 10 rows in the north.
    fn raster_with_nodata<C: colortype::ColorType>(
        name: &str,
        nodata: C::Inner,
        tag: Option<&str>,
        value: impl Fn(u32) -> C::Inner,
    ) -> DegreeRaster
    where
        C::Inner: Copy,
        [C::Inner]: TiffValue,
    {
        DegreeRaster::new::<C, _>(name, false, (10.0, 50.0), (40, 40), tag, |x, y| {
            [if y < 10 { nodata } else { value(x) }]
        })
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
                Some(gray(f64::from(value(x, y)) - min, max - min))
            })
            .unwrap();
        }
    }

    #[test]
    fn nodata_is_matched_by_the_original_value() {
        // 100 to 139 from west to east, and nodata in the north
        for (name, nodata_in_file, tag, option) in [
            ("nodata_tag", -9999.0, Some("-9999"), None),
            ("nodata_option", -9999.0, None, Some("-9999")),
            ("nodata_min", f32::MIN, Some("-3.40282347e+38"), None),
            ("nodata_nan", f32::NAN, Some("nan"), None),
        ] {
            let rasters = [raster_with_nodata::<colortype::Gray32Float>(
                name,
                nodata_in_file,
                tag,
                |x| 100.0 + x as f32,
            )];
            check_converted_tile(&rasters, option, None, |x, y| {
                (y >= 10).then_some(gray(f64::from(x), 39.0))
            })
            .unwrap();
        }
    }

    #[test]
    fn open_sources_rejects_sparse_files() {
        let raster = DegreeRaster::new::<colortype::Gray8, _>(
            "sparse",
            false,
            (10.0, 50.0),
            (40, 40),
            None,
            |_, _| [7],
        );
        let paths = vec![raster.0.clone()];
        let (decoders, _) = open_sources(paths.clone()).unwrap();
        let offsets: Vec<u8> = decoders
            .with_decoder(0, |decoder| Ok(decoder.get_tag_u64_vec(Tag::StripOffsets)?))
            .unwrap()
            .into_iter()
            .flat_map(|offset| (offset as u32).to_ne_bytes())
            .collect();

        // Remove the second chunk.
        let mut file = std::fs::read(&raster.0).unwrap();
        let at = file
            .windows(offsets.len())
            .position(|bytes| bytes == offsets)
            .unwrap();
        file[at + 4..at + 8].fill(0);
        std::fs::write(&raster.0, file).unwrap();

        let err = open_sources(paths).err().unwrap().to_string();
        assert!(err.contains("sparse TIFF"), "{err}");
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
        const SAMPLE_FORMAT: &'static [tags::SampleFormat] = C::SAMPLE_FORMAT;

        fn horizontal_predict(row: &[Self::Inner], result: &mut Vec<Self::Inner>) {
            C::horizontal_predict(row, result);
        }
    }

    #[test]
    fn nodata_of_min_is_white_u8_is_the_original_value() {
        let value = |x: u32| x as u8 * 6;
        for (name, tag, north) in [
            ("white_u8", Some("255"), None),
            ("white_u8_without_nodata", None, Some(0)),
        ] {
            let rasters = [raster_with_nodata::<MinIsWhite<colortype::Gray8>>(
                name, 255, tag, value,
            )];
            check_converted_tile(&rasters, None, None, |x, y| {
                if y < 10 { north } else { Some(255 - value(x)) }
            })
            .unwrap();
        }
    }

    #[test]
    fn nodata_and_range_of_min_is_white_u16_are_original_values() {
        let value = |x: u32| x as u16 * 15;
        for (name, nodata, range, min, max) in [
            ("white_u16", Some("65535"), None, 0.0, 585.0),
            (
                "white_u16_range",
                Some("65535"),
                Some("100,400"),
                100.0,
                400.0,
            ),
            ("white_u16_without_nodata", None, None, 0.0, 65535.0),
        ] {
            let rasters = [raster_with_nodata::<MinIsWhite<colortype::Gray16>>(
                name, 65535, None, value,
            )];
            check_converted_tile(&rasters, nodata, range, |x, y| {
                let v = if y < 10 { 65535 } else { value(x) };
                (y >= 10 || nodata.is_none()).then_some(gray(max - f64::from(v), max - min))
            })
            .unwrap();
        }
    }

    #[test]
    fn nodata_of_min_is_white_floats_is_the_original_value() {
        for (name, nodata, tag) in [
            ("white_f32", -9999.0, "-9999"),
            // `1 - (1 - v)` is not exactly `v`.
            ("white_f32_rounded", 0.1, "0.1"),
            ("white_f32_min", f32::MIN, "-3.40282347e+38"),
        ] {
            let rasters = [raster_with_nodata::<MinIsWhite<colortype::Gray32Float>>(
                name,
                nodata,
                Some(tag),
                |x| x as f32,
            )];
            check_converted_tile(&rasters, None, None, |x, y| {
                (y >= 10).then_some(gray(f64::from(39 - x), 39.0))
            })
            .unwrap();
        }
    }

    #[test]
    fn each_file_is_compared_with_its_own_nodata() {
        // Both files have a black border, which is nodata, and white next to it. As MinIsWhite, black
        // is 255 and white is 0.
        let black_is_255 = |x: u32| if x < 10 { 255 } else { x as u8 - 10 };
        let size = (40, 20);
        let rasters = [
            DegreeRaster::new::<MinIsWhite<colortype::Gray8>, _>(
                "border_255",
                false,
                (10.0, 50.0),
                size,
                Some("255"),
                |x, _| [black_is_255(x)],
            ),
            DegreeRaster::new::<colortype::Gray8, _>(
                "border_0",
                false,
                (10.0, 30.0),
                size,
                Some("0"),
                |x, _| [255 - black_is_255(x)],
            ),
        ];
        check_converted_tile(&rasters, None, None, |x, _| {
            (x >= 10).then_some(255 - black_is_255(x))
        })
        .unwrap();

        // 100 to 390, and nodata in the west. Without the tag, it is a value like any other, and the
        // minimum of the range.
        let rasters = [
            ("own_nodata_1", 0, 10, -32768, Some("-32768")),
            ("own_nodata_2", 10, 10, -9999, Some("-9999")),
            ("own_nodata_none", 20, 20, -9999, None),
        ]
        .map(|(name, first_row, height, nodata, tag)| {
            DegreeRaster::new::<colortype::GrayI16, _>(
                name,
                false,
                (10.0, 50.0 - f64::from(first_row)),
                (40, height),
                tag,
                |x, _| [if x < 10 { nodata } else { x as i16 * 10 }],
            )
        });
        check_converted_tile(&rasters, None, None, |x, y| {
            let v = if x < 10 { -9999 } else { x as i32 * 10 };
            (x >= 10 || y >= 20).then_some(gray(f64::from(v + 9999), 390.0 + 9999.0))
        })
        .unwrap();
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
            Some(gray(distance, 780.0))
        })
        .unwrap();
    }
}
