# Algorithms and Data Flow

This document describes the current conversion/resampling strategy used by `geotiff-to-pmtiles`.

## Pipeline

1. Expand input path(s): a single file or a glob pattern.
2. Load each raster and georeference transform.
3. Reproject source corners into Web Mercator (`EPSG:3857`).
4. Build tile coverage from union extent.
5. For each tile, map tile corners back into each source raster.
6. Render a `256x256` RGBA image.
7. Encode to AVIF or PNG (selected via `--tile-format`) and write into PMTiles.

## Georeferencing Priority

Transforms are resolved in this order:

1. `ModelTransformationTag`
2. `ModelPixelScaleTag` + `ModelTiepointTag`
3. Adjacent world file (`.tfw`, `.TFW`, `.tifw`, `.TIFW`)

CRS is read from `GeoKeyDirectoryTag`; when missing, `--src-crs` is required.

## Tile Selection

- Minimum/base zoom is chosen so one tile edge is at least the largest side of the source union extent.
- This yields 1–4 base tiles in most cases.
- For `convert`, default range is `min_zoom..=min_zoom+3` unless overridden.

## Sampling Rules

## Nearest

- For each output pixel, each source proposes a sample.
- Candidate comes from a 2x2 neighborhood around projected source coordinate.
- Out-of-bounds and nodata are ignored.
- The nearest valid candidate (in source pixel distance) wins.

## Bilinear

- Uses weighted 2x2 interpolation.
- Out-of-bounds and nodata neighbors are ignored; weights are renormalized.
- If all neighbors are invalid, pixel becomes transparent.
- With multiple sources, current policy is: first source in input order that yields a valid bilinear sample wins.

## Average

- Each output pixel's footprint in source space is the parallelogram spanned by the source-space steps to the next column and the next row. It is approximated by its axis-aligned bounding box.
- Every source pixel overlapping the box contributes with weight equal to its overlap area (pixel `k` covers `[k - 0.5, k + 0.5]`).
- Out-of-bounds and nodata pixels are ignored; weights are renormalized. If none is valid, the source yields no sample.
- Colors are averaged with premultiplied alpha, so transparent pixels do not darken the result.
- When upsampling, the box is smaller than a source pixel, so the result is close to nearest.
- With multiple sources, the footprint is filled from the sources in input order: each source contributes the fraction of the footprint it covers (valid pixels only), limited to what earlier sources left uncovered. Adjacent sources are therefore blended across their seam, and where sources overlap the earlier one keeps priority. The fill only knows how much of the footprint each source covers, not where, so on the boundary of an earlier source that a later one overlaps, the boundary pixels mix in the later source's average over its whole coverage.

## Nodata

`--nodata` supports:

- grayscale value (`0`)
- RGB triplet (`255,255,255`)

Matched nodata pixels are treated as transparent (`alpha=0`) and excluded from interpolation.

## Unsupported Features

- **Planar TIFF** (`PlanarConfiguration=2`): rejected at load time. Only chunky/interleaved layout is supported.
- **JPEG-in-TIFF** (compression 7): not implemented. Use Deflate or LZW compressed inputs instead.
