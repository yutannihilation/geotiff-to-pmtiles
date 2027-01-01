# geotiff-to-pmtiles

A simple CLI for converting GeoTIFF files to PMTiles.

```sh
geotiff-to-pmtiles /path/to/*.tif
```

Compared to the existing solutions:

- Single statically linked binary with no external runtime dependencies.
- Supports multiple input TIFF files directly (i.e. so no pre-merge step with `gdal merge` or `gdalbuildvrt`).
- Supports AVIF, PNG, and WebP tiles.

## Installation

Pre-built binaries can be found at [Releases](https://github.com/yutannihilation/geotiff-to-pmtiles/releases).

## Usages

```
Usage: geotiff-to-pmtiles [OPTIONS] <INPUT>...

Arguments:
  <INPUT>...  Input GeoTIFF path(s) and/or glob pattern(s) (e.g. data/*.tif data/a.tif)

Options:
  -o, --output <OUTPUT>
          Output PMTiles path [default: out.pmtiles]
      --src-crs <SRC_CRS>
          Source CRS as an EPSG code (e.g. "EPSG:4326") or a PROJ string. Overrides the CRS of the input files
      --nodata <NODATA>
          NoData value in the input files, e.g. "0", "-9999" or "255,255,255". If omitted, it is the GDAL_NODATA tag of each file
      --range <MIN,MAX>
          Values to map to 0 and 255 in the tiles, e.g. "0,4000". If omitted, it is the minimum and maximum of all input files. Ignored for 8-bit files, which are not scaled
      --min-zoom <MIN_ZOOM>
          Minimum zoom level. If omitted, it is auto-determined
      --max-zoom <MAX_ZOOM>
          Maximum zoom level. If omitted, defaults to min_zoom + 3
      --resampling <RESAMPLING>
          Resampling method [default: average] [possible values: nearest, bilinear, average]
      --tile-format <TILE_FORMAT>
          Tile image format [default: avif] [possible values: avif, png, webp-lossless, webp-lossy]
      --quality <AVIF_QUALITY>
          AVIF quality in the range 1..=100 (higher is better quality, larger files). Ignored for other formats [default: 55]
      --speed <AVIF_SPEED>
          AVIF speed in the range 1..=10 (lower is slower but better compression). Ignored for other formats [default: 4]
      --png-compression <PNG_COMPRESSION>
          PNG compression preset. Ignored for other formats [default: balanced] [possible values: fast, balanced, high]
      --webp-quality <WEBP_QUALITY>
          WebP quality for lossy mode in the range 1..=100 (higher is better quality, larger files). Ignored for other formats [default: 75]
  -h, --help
          Print help
```

### Examples

```sh
# specify output (default: out.pmtiles)
geotiff-to-pmtiles -o /path/to/out.pmtiles /path/to/*.tif

# specify zoom levels (defaults: min zoom auto, max zoom = min + 3)
geotiff-to-pmtiles --min-zoom 14 --max-zoom 18 /path/to/*.tif

# photo tiles (e.g. ortho): lossy AVIF + average (default)
geotiff-to-pmtiles /path/to/*.tif

# data tiles (e.g. DEM, land cover): lossless PNG + nearest
geotiff-to-pmtiles --tile-format png --resampling nearest /path/to/*.tif

# 16-bit or float data: map 0..4000 to 0..255 (default: minimum and maximum of all inputs)
geotiff-to-pmtiles --range 0,4000 /path/to/*.tif

# if CRS is missing, use --src-crs option
geotiff-to-pmtiles --src-crs EPSG:6677 /path/to/*.tif
```

## Output tile format

All tiles are 512×512 pixels. When using the tiles in a map viewer, set `tileSize: 512` (e.g. in MapLibre GL JS or Leaflet).

| Format | Encoding | File size | Speed | Best for |
|--------|----------|-----------|-------|----------|
| AVIF (default) | Lossy | Smallest | Slow | Photo imagery (ortho, satellite) |
| WebP lossy | Lossy | Small | Medium | Photo imagery, wider viewer support |
| WebP lossless | Lossless | Medium | Medium | Data rasters with good compression |
| PNG | Lossless | Largest | Fast | Data rasters (DEM, land cover) |

**Important:** Lossy encoding (AVIF, WebP lossy) alters pixel values, which corrupts data tiles like DEM where exact values matter. For data rasters, use a lossless format (`png` or `webp-lossless`) with `--resampling nearest` to preserve original values. This is possible only for 8-bit inputs, because other types are scaled to 8 bits (see below).

### Inputs that are not 8-bit

Tiles have 8 bits per band. Unsigned 8-bit inputs are used as they are. Values of all other types (e.g. 16-bit integers or floats) are scaled linearly to 0–255, in the same way for all input files and color bands:

- By default, the minimum and maximum of all input files become 0 and 255. Nodata, NaN, infinite values and fully transparent pixels don't count. Finding them requires reading all files once more. The range is printed, and it depends on the input files.
- With `--range MIN,MAX`, `MIN` becomes 0 and `MAX` becomes 255. Values outside are clamped. Use this to get the same colors in separate runs, to skip reading the files twice, or if a few outliers reduce the contrast.
- In MinIsWhite files (`PhotometricInterpretation=0`), the range consists of the original values, too, but the minimum becomes 255 and the maximum 0.

A band that is tagged as alpha (`ExtraSamples`) is scaled separately: the maximum of the type (16-bit), 255 (32-bit and 64-bit integers) or 1 (floats) is opaque. Other bands after the colors, e.g. near infrared, are ignored.

## Notes
- If GeoTIFF georeferencing tags are missing, the tool falls back to adjacent world files (`.tfw`, `.TFW`, `.tifw`, `.TIFW`) when available.
- `--src-crs` is required when CRS metadata is missing. It accepts an EPSG code or a PROJ string, and overrides the CRS of the input files if they have one.
- Datum shifts to WGS 84:
  - Datums within 2 m of WGS 84 (e.g. JGD2011, NAD83, ETRS89) are used without a shift.
  - For some national datums (e.g. Tokyo Datum, OSGB36, CH1903+, Amersfoort), a built-in approximate shift is used and a note with its accuracy is printed. See `src/resample/datum_shifts.rs` for the list.
  - Any other datum (e.g. NAD27, ED50) is an error because the shift is unknown. Specify it with a PROJ string, e.g. `--src-crs "+proj=utm +zone=13 +ellps=clrk66 +units=m +towgs84=-8,160,176"`. This also replaces a built-in shift.
  - A CRS on a sphere (e.g. MODIS sinusoidal, EPSG:3408) is an error, too. Add `+nadgrids=@null` to the PROJ string to use its latitudes as they are, e.g. `--src-crs "+proj=sinu +R=6371007.181 +nadgrids=@null"`. Do not use `+towgs84=0,0,0`, which shifts them by up to about 21 km.
- Custom projections (without an EPSG code) in a GeoTIFF are not read. Specify them with `--src-crs`; `gdalsrsinfo -o proj4 <file>` shows the PROJ string.
- Equidistant Cylindrical on an ellipsoid (EPSG:4087, or `+proj=eqc` in a PROJ string) is not supported. PROJ 9.8 changed how it is calculated, so the workaround depends on which version made the file.
  - If it was made with PROJ older than 9.8 (e.g. by GDAL), use `--src-crs "+proj=eqc +R=6378137 +nadgrids=@null"` for EPSG:4087. For a PROJ string whose datum is equivalent to WGS 84, add `+R=6378137 +nadgrids=@null` to it.
  - Otherwise, reproject the file first, e.g. with `gdal raster reproject -d EPSG:3857` (with PROJ 9.8 or later, or with an older one if the file was made with it).
- Miller Cylindrical on an ellipsoid (`+proj=mill` in a PROJ string) is not supported either. Use `--src-crs "+proj=mill +R_A +datum=WGS84"` for ESRI:54003.
- `--nodata` supports values like `0`, `-9999`, `nan` or `255,255,255` and maps nodata output to alpha `0`. It is compared with the original values in the input files, before they are scaled to 8 bits. It applies to all files. If omitted, each file is compared with its own `GDAL_NODATA` tag, and files without the tag have no nodata. NaN is always nodata. Since JPEG is lossy, pixels near the nodata area of JPEG-compressed files may not match the value exactly, which can leave specks along the edges.
- Low zoom levels need the whole input, decoded, in memory at once. This includes the default minimum zoom level, at which the input fits in a few tiles. If the input is larger than the memory, specify `--min-zoom` about 3 levels below the native resolution of the input, together with `--max-zoom`.
- Resampling methods:
  - `nearest`: chooses nearest valid sample.
  - `bilinear`: weighted interpolation that ignores invalid/nodata neighbors.
  - `average` (default): area-weighted mean of all source pixels covered by each output pixel, ignoring invalid/nodata pixels. Reduces aliasing (moiré, broken thin lines) at zoom levels where the source is downsampled, and equals `bilinear` where it is upsampled.

## Unsupported TIFF Features

This tool targets the most common GeoTIFF configurations. The following rare
features are intentionally unsupported to keep the codebase simple:

- **Planar configuration** — Only chunky (interleaved) pixel layout
  (`PlanarConfiguration=1`) is supported. Separate-plane TIFFs
  (`PlanarConfiguration=2`) are rejected at load time. Most GeoTIFF writers
  default to chunky.
- **Sparse files** — Files in which some tiles or strips are missing, e.g.
  written by GDAL with `SPARSE_OK=TRUE`, are rejected at load time.
- **Some kinds of YCbCr color** — Usual JPEG-compressed YCbCr files are
  supported and converted to RGB. YCbCr files are rejected at load time if they
  are not 8-bit, have non-standard `YCbCrCoefficients` (other than ITU-R BT.601),
  or combine chroma subsampling with compression other than JPEG.
- **RGB with alpha after another extra band** — If the photometric
  interpretation is RGB, alpha is used only if it is the 4th band. It is ignored
  after e.g. near infrared, so the pixels are opaque. Select the bands beforehand,
  e.g. with `gdal_translate -b 1 -b 2 -b 3 -b 5`.

If you encounter one of the first three, convert the file beforehand with GDAL:

```sh
# Re-encode to Deflate, chunky layout
gdal raster convert input.tif output.tif --co COMPRESS=DEFLATE --co INTERLEAVE=PIXEL
```

## Development Utilities

Generate benchmark GeoTIFF/world-file fixtures with:

```sh
cargo run --manifest-path tools/generate-bench-data/Cargo.toml
```
