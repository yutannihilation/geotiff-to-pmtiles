# Algorithms and Data Flow

This document describes the current conversion/resampling strategy used by `geotiff-to-pmtiles`.

## Pipeline

1. Expand input path(s): a single file or a glob pattern.
2. Load each raster and georeference transform.
3. Reproject source corners into Web Mercator (`EPSG:3857`).
4. Build tile coverage from union extent.
5. For each tile, build a piecewise-bilinear tile → source raster mapping (see below).
6. Render a `512x512` RGBA image.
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

## Tile → Source Mapping

Web Mercator → source CRS is not affine, so interpolating source pixel positions
from the four tile corners alone is inaccurate: for a `512x512` tile the error
is about 1 output pixel at z8, 4 px at z6 and 15–25 px at z4 (any non-equatorial
location, geographic or projected source CRS alike), shrinking 4x per zoom level.

Each tile therefore gets a `TileMapping`: a `cells x cells` grid whose corners
hold the exact source pixel position (reprojection + inverse geotransform) and inside
which positions are bilinearly interpolated.

- Refinement starts from the 4 corners (`cells = 1`).
- The exact mapping is evaluated at the midpoints that a `2 * cells` grid would
  add; if the interpolation error there exceeds `MAX_REPROJECTION_ERROR_PX`
  (0.125 output pixels, converted to source pixels with the tile's shortest edge
  scale), `cells` doubles and the pass repeats. `cells` is capped at 64.
  The edge scale is a tile-wide average, so where the local scale is smaller
  (e.g. the high-latitude side of a coarse tile) the true error can exceed the
  target by roughly 15%; this is accepted for simplicity.
- Fine zoom levels typically stay at `cells = 1` (9 reprojections per tile and
  source); coarse levels use 16–32 cells, up to the cap of 64 (a warning is
  printed when the cap is hit without meeting the target).
- Rendering steps each row additively inside a cell and re-seeds the cursor at
  cell boundaries; overall throughput is within a few percent of the old
  corner-only mapping.
- If a source cannot be mapped for a tile (reprojection error, collapsed tile), the
  source is skipped for that tile and a warning is printed.
- The chunk bounding box for prefetching is taken over all control points.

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
- The box is at least one source pixel wide. A one-pixel box overlaps the two neighboring pixels by exactly the bilinear weights, so when upsampling the result equals bilinear.
- With multiple sources, the footprint is filled from the sources in input order: each source contributes the fraction of the footprint it covers (valid pixels only), limited to what earlier sources left uncovered. Adjacent sources are therefore blended across their seam, and where sources overlap the earlier one keeps priority. The fill only knows how much of the footprint each source covers, not where, so on the boundary of an earlier source that a later one overlaps, the boundary pixels mix in the later source's average over its whole coverage.

## Nodata

`--nodata` supports:

- grayscale value (`0`)
- RGB triplet (`255,255,255`)

Matched nodata pixels are treated as transparent (`alpha=0`) and excluded from interpolation.

The comparison is exact. JPEG-compressed sources are lossy, so pixels near a nodata area may differ slightly from the nodata value and remain as specks.

## YCbCr Color

YCbCr sources, which are mostly JPEG-compressed, are converted to RGB once when a chunk is decoded, so nodata matching and resampling always work on RGB. The `tiff` crate decompresses the JPEG and upsamples the chroma. The conversion is that of ITU-R BT.601 with full-range values:

```
R = Y + 1.402 (Cr - 128)
G = Y - 0.344 (Cb - 128) - 0.714 (Cr - 128)
B = Y + 1.772 (Cb - 128)
```

## Unsupported Features

- **Planar TIFF** (`PlanarConfiguration=2`): rejected at load time. Only chunky/interleaved layout is supported.
- **Some kinds of YCbCr color**: rejected at load time if not 8-bit, if `YCbCrCoefficients` is not ITU-R BT.601, or if the chroma is subsampled and the compression is not JPEG.
