# Algorithms and Data Flow

This document describes the current conversion/resampling strategy used by `geotiff-to-pmtiles`.

## Pipeline

1. Expand input path(s): a single file or a glob pattern.
2. Load each raster and georeference transform.
3. Reproject source edges into Web Mercator (`EPSG:3857`).
4. Build tile coverage from union extent.
5. Unless all inputs are 8-bit, find the range of their values (see below).
6. For each tile, build a piecewise-bilinear tile → source raster mapping (see below).
7. Render a `512x512` RGBA image.
8. Encode to AVIF or PNG (selected via `--tile-format`) and write into PMTiles.

## Georeferencing Priority

Transforms are resolved in this order:

1. `ModelTransformationTag`
2. `ModelPixelScaleTag` + `ModelTiepointTag`
3. Adjacent world file (`.tfw`, `.TFW`, `.tifw`, `.TIFW`)

CRS is read from `GeoKeyDirectoryTag`; when missing, `--src-crs` is required.

## Tile Selection

- Minimum/base zoom is chosen so one tile edge is at least the largest side of the source union extent.
- The extent beyond ±85.05° of latitude, where there are no tiles, doesn't count.
- This yields 1–4 base tiles in most cases.
- For `convert`, default range is `min_zoom..=min_zoom+3` unless overridden.
- Longitudes of a source can be outside of ±180° (e.g. 0° to 360°). Its bounds are split at
  the antimeridians, and each part is moved by a multiple of 360° to where the tiles are.
  To render a tile, its bounds are moved back. A tile that needs several parts (e.g. the one
  with the seam of a 0° to 360° raster) gets a mapping for each, as if they were different sources.
- Most projected CRSs have the same coordinates for longitudes that differ by 360°, and the
  inverse projection returns longitudes within ±180°, which jump at the antimeridian. To get
  continuous bounds, the edge of the raster is followed in 64 steps per side, and each
  longitude is moved by a multiple of 360° to be closest to the previous one. The path is
  slightly inside of the edge, because the longitude jumps by 180° at a pole on the edge.
  Tile bounds are not moved back for these CRSs, and a source is used only once per tile.
- A raster that contains a pole (e.g. EPSG:3031) has no such continuous range. Its bounds are
  the whole width of the world and reach to the pole. The same applies if the range is 360°
  or more.
- An excess of half a pixel or less is not a part of its own.
- The base zoom and the center are chosen from the smallest arc around the world that contains
  all parts, so data across the antimeridian doesn't start at z0, whether it is in one file or
  in several ones, and however their longitudes are written.
- The bounds in the PMTiles header can't cross the antimeridian. They are -180° to 180° if a
  source does.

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
  scale; the ends of an edge can be the same place at z0, so edges are measured
  via their midpoints), `cells` doubles and the pass repeats. `cells` is capped at 64.
  The edge scale is a tile-wide average, so where the local scale is smaller
  (e.g. the high-latitude side of a coarse tile) the true error can exceed the
  target by roughly 15%; this is accepted for simplicity.
- With `cells = 1`, 4 more points are checked. The z0 tile is symmetric about the
  equator, so the error is zero at all of the first midpoints.
- Fine zoom levels typically stay at `cells = 1` (13 reprojections per tile and
  source); coarse levels use 16–32 cells, up to the cap of 64 (a warning is
  printed when the cap is hit without meeting the target).
- Rendering steps each row additively inside a cell and re-seeds the cursor at
  cell boundaries; overall throughput is within a few percent of the old
  corner-only mapping.
- A coarse tile can reach far outside the area where the source CRS is usable. If a
  point can't be projected, the grid is refined to 64 cells and only the cells
  touching such points are left out (transparent).
- In a grid of 64 cells, a cell is also left out if its center doesn't come back to the
  same cell when it is transformed to the source CRS and back. This is the case where
  the projection is cut open (a cell with corners on both sides would span the whole
  source) or returns the same coordinates for two places (e.g. EPSG:2056 for the
  antipode of Switzerland).
- If no cell is left or the tile collapses to a point, the source is skipped for that
  tile and a warning is printed.
- The chunk bounding box for prefetching is taken over the remaining cells.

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

- grayscale value (`0`, `-9999`, `nan`)
- RGB triplet (`255,255,255`)

`--nodata` applies to all files. Without it, each file is compared with its own `GDAL_NODATA` tag, so files with different values can be converted together, and a file without the tag has no nodata. A value that the sample type of the file can't have (e.g. `-9999` for 8-bit) is ignored with a warning.

Nodata is matched once when a chunk is decoded, with the original samples before they are scaled to 8 bits. Different values can have the same 8-bit value, so matching after scaling would also hit valid pixels. For floats, the nodata value is rounded to the precision of the samples first. Like in GDAL, it is also clamped for 16-bit floats, which makes it `-65504` if it is the minimum of 32-bit floats. NaN has no color, so it is always nodata.

A sparse TIFF doesn't contain all chunks. If it is not 8-bit, the samples of a missing chunk are the nodata value of the file, or 0 if there is none, as in GDAL.

The `tiff` crate inverts the samples if 0 is white (`PhotometricInterpretation`). This is undone before nodata matching and scaling, so that nodata and `--range` are values of the input file. The 8-bit result is inverted instead. Floats are rounded by the inversion, and so is their nodata value, so values that differ from it by less than the rounding error (about 1e-7 for 32-bit floats near 0) are nodata, too.

Matched nodata pixels are treated as transparent (`alpha=0`) and excluded from interpolation.

## Scaling to 8 Bits

Unsigned 8-bit samples are used as they are. Samples of all other types are scaled linearly to 0–255 when a chunk is decoded, and everything after that works on 8 bits.

- There is only one range for all chunks, files and color bands. A range per chunk or file would be visible as seams, and a range per band would change the hue.
- By default, it is the minimum and maximum of all files that are not 8-bit. They are decoded completely before rendering, in parallel. Nodata (also in only some of the bands), infinity, fully transparent pixels, alpha and bands that are not rendered (e.g. near infrared) don't count. Nothing is sampled, so the range is exact, unlike the one of `gdal_translate -scale`.
- `--range MIN,MAX` skips the scan. The result is the same as with `gdal_translate -ot Byte -scale MIN MAX 0 255`.
- If 0 is white, the minimum of the range becomes 255 and the maximum 0.
- Alpha is scaled from 0 to the value that GDAL uses for opaque: the maximum for 8-bit and 16-bit types and 255 for larger integers. It is 1 for floats, and larger values are clamped. Only the first band that the file says is alpha (`ExtraSamples`) is used; without one, the pixels are opaque. If there are at least 3 bands before it, they are RGB. Otherwise, the first one is gray.

## YCbCr Color

YCbCr sources, which are mostly JPEG-compressed, are converted to RGB once when a chunk is decoded, so nodata matching and resampling always work on RGB. The `tiff` crate decompresses the JPEG and upsamples the chroma. The conversion is that of ITU-R BT.601 with full-range values.

## Unsupported Features

- **Planar TIFF** (`PlanarConfiguration=2`): rejected at load time. Only chunky/interleaved layout is supported.
- **Some kinds of YCbCr color**: rejected at load time. See `README.md` for the list.
