# Changelog

<!-- next-header -->
## [Unreleased] (ReleaseDate)

## [v0.0.15] (2027-01-01)

This release changes the output of nearly all inputs. Most of the differences are too small to see. The changes that can require action are the handling of CRSs, and of inputs that are not 8-bit.

### Breaking changes

#### Small changes in the output

- The default resampling method is now `average` instead of `bilinear`. Pass `--resampling bilinear` to get the previous output.
- The image moves by half a source pixel to the lower right (south-east) for most GeoTIFFs. See "Bug fixes".
- The image moves by up to half an output pixel near the edges of each tile. See "Bug fixes".

#### CRS

PROJ is replaced with `epsg-utils` and `proj4rs`, which are written in Rust. They don't provide the datum shift to WGS 84 for every CRS, as PROJ does, so some CRSs now need `--src-crs` or are no longer supported.

- Datums that differ from WGS 84 by less than 2 m (e.g. JGD2011, NAD83, ETRS89) are used without a shift.
- Some national datums (e.g. Tokyo Datum, OSGB36, CH1903+, Amersfoort) use a built-in approximate shift, and a note with its accuracy is printed.
- Any other datum (e.g. NAD27, ED50) is now an error, because the shift is unknown. Specify it with `--src-crs`, e.g. `--src-crs "+proj=utm +zone=13 +ellps=clrk66 +units=m +towgs84=-8,160,176"`.
- A CRS on a sphere (e.g. MODIS sinusoidal, EPSG:3408) is an error, too. Add `+nadgrids=@null` to the PROJ string to use its latitudes as they are, e.g. `--src-crs "+proj=sinu +R=6371007.181 +nadgrids=@null"`.
- Equidistant Cylindrical on an ellipsoid (EPSG:4087, or `+proj=eqc` in a PROJ string) is an error, because `proj4rs` supports it only on a sphere and would misplace the image by up to about 25 km. See the README for workarounds.
- Miller Cylindrical on an ellipsoid (`+proj=mill` in a PROJ string) is an error for the same reason. Use `+proj=mill +R_A +datum=WGS84` for ESRI:54003.
- `--src-crs` accepts only EPSG codes and PROJ strings. WKT and CRS names are no longer supported.
- Some deprecated EPSG codes, and geographic CRSs in grads (e.g. EPSG:4807), are no longer supported.

Besides:

- `--src-crs` now overrides the CRS of the input files. Previously, it was ignored if a file had one.
- GeoTIFFs with a custom projection (without an EPSG code) are now an error. Previously, projected coordinates were treated as degrees, so the output was wrong. Specify the projection with `--src-crs`; `gdalsrsinfo -o proj4 <file>` shows the PROJ string.

#### Inputs that are not 8-bit

Tiles have 8 bits per band, so other inputs (e.g. 16-bit integers or floats) are scaled to 0–255. Unsigned 8-bit inputs are used as they are, and are not affected.

- Values are now scaled by one range for all input files: their minimum and maximum, or `--range MIN,MAX`. Previously, each TIFF tile or strip was scaled by its own minimum and maximum. So the same value had different colors in different places, with visible seams between TIFF tiles or strips, and between input files. The colors of the output change.
- The range is printed, and depends on the input files. Use `--range` to get the same colors in separate runs. Without it, the input files are read twice.
- An alpha band is no longer scaled together with the colors. Only a band that is tagged as alpha (`ExtraSamples`) is used, also if it is the 5th or a later band. Other extra bands (e.g. near infrared) no longer make pixels transparent.

#### Nodata

- `--nodata` and the `GDAL_NODATA` tag are now compared with the original values in the input files instead of the ones scaled to 8 bits. So values that don't fit 8 bits (e.g. `-9999`, `65535` or `nan`) are now supported, and nodata no longer affects the colors of other pixels. NaN is always transparent.
- In MinIsWhite files (`PhotometricInterpretation=0`), the original values are used, too. Previously, they were compared after 0 and 255 had been swapped, e.g. `255` made pixels with the value 0 transparent. If you passed an inverted value to `--nodata` because of this, pass the original one.
- Without `--nodata`, each input file is now compared with its own `GDAL_NODATA` tag. Files with different values are no longer an error. Files without the tag no longer use the value of the other files; pass `--nodata` to use one value for all files.

#### Sparse files

- Files in which some tiles or strips are missing (e.g. written by GDAL with `SPARSE_OK=TRUE`) are now rejected with a clear error. They are not supported. Previously, the missing parts had random colors in uncompressed files, and compressed files failed while they were converted.

### New features

- Add `--range MIN,MAX` to choose the values that become 0 and 255 in the tiles for inputs that are not 8-bit. Values outside are clamped.
- Add `--resampling average`, which averages all source pixels covered by each output pixel. It avoids aliasing (moiré, broken thin lines) at zoom levels where the source is downsampled and equals `bilinear` where the source is upsampled.
- GeoTIFFs with YCbCr color (mostly JPEG-compressed) are now converted with correct colors. Previously, Y, Cb and Cr were treated as R, G and B. Uncommon kinds of YCbCr that cannot be converted are an error.

### Performance improvements

- TIFF chunks are now decoded in parallel, which makes the conversion of compressed files faster. Chunks that are needed again shortly after are no longer decoded again. ([#69](https://github.com/yutannihilation/geotiff-to-pmtiles/issues/69))
- All resampling methods are faster. In particular, `average` and `bilinear` take about half the time to render tiles. ([#70](https://github.com/yutannihilation/geotiff-to-pmtiles/issues/70))
- Less memory is used when there are many zoom levels. Encoded tiles are now written every 256 tiles instead of piling up until all lower zoom levels are finished, and the number of source pixels that are decoded at once is limited. ([#71](https://github.com/yutannihilation/geotiff-to-pmtiles/issues/71))

### Bug fixes

#### Position of the image

- PixelIsArea rasters, i.e. most GeoTIFFs, are no longer shifted by half a source pixel to the upper left (north-west). PixelIsPoint rasters and inputs georeferenced with a world file were already placed correctly.
- Output pixels are now sampled at their centers. Previously, the first and the last pixel of a tile were sampled on its edges, so each tile was stretched by 1 pixel, and the pixels on both sides of an edge were the same. Rasters aligned to the tile grid no longer get nearly empty tiles next to their edges.
- `--resampling nearest` no longer leaves a transparent line where output pixels are exactly on an edge of the raster, e.g. at 180°W or 180°E for a global raster.

#### Low zoom levels

These affect inputs in a CRS other than Web Mercator. Tiles at fine zoom levels are unchanged.

- The image is no longer distorted at low zoom levels. The position in the source was calculated only for the 4 corners of a tile and interpolated between them, which is accurate only if the tile covers a small area: the image was off by about 1 output pixel at z8, 4 pixels at z6 and 15–25 pixels at z4. Now a tile is divided into smaller cells until the error is about 0.125 output pixels.
- Tiles at low zoom levels are no longer missing for sources in a projected CRS (e.g. z0 and z1 for UTM). Only the parts of a tile that the CRS can't represent are left out. ([#50](https://github.com/yutannihilation/geotiff-to-pmtiles/issues/50))
- Sources in some projected CRSs (e.g. EPSG:2056, EPSG:3832) no longer appear a second time on the other side of the world at z0.

#### Antimeridian, poles and bounds

- Rasters in degrees (or Web Mercator) with longitudes above 180° or below -180°, e.g. from 0° to 360° or from 170° to 190°, are now converted completely. Previously, the part beyond the antimeridian was missing. ([#56](https://github.com/yutannihilation/geotiff-to-pmtiles/issues/56))
- Rasters in a projected CRS that cross the antimeridian (e.g. EPSG:3832 from 170° to 190°, or UTM zones 1 and 60) or contain a pole (e.g. EPSG:3031) now get the right tiles, bounds and default zoom levels. Previously, the bounds covered the longitudes where the raster is not.
- If a raster crosses the antimeridian, the bounds in the PMTiles header are -180° to 180°, and the default zoom levels follow the actual extent of the inputs on both sides of it, instead of starting at z0.
- The default zoom levels no longer start too low for rasters that reach beyond ±85.05° of latitude. The area beyond it, where there are no tiles, was taken into account.
- The bounds of rasters in a projected CRS now include the middle of the edges, not only the corners. Previously, tiles could be missing at an edge that is curved in Web Mercator.

#### Others

- Conversion of many input files no longer fails with "Too many open files". Only a limited number of files is kept open. ([#68](https://github.com/yutannihilation/geotiff-to-pmtiles/issues/68))

## [v0.0.14] (2026-03-31)

### New features

- Add WebP tile format support with `--tile-format webp-lossless` and `--tile-format webp-lossy` options. Use `--webp-quality` to control lossy quality (default: 75).

## [v0.0.13] (2026-03-30)

### Breaking changes

- Increased tile size from 256×256 to 512×512 pixels. Map viewers consuming the output must be configured with `tileSize: 512`.

## [v0.0.12] (2026-03-08)

### New features

- Add `--tile-format` option to choose between AVIF (default) and PNG tile encoding, with `--png-compression` preset (fast/default/best).

## [v0.0.11] (2026-03-06)

### Breaking changes

- Dropped support for planar (PlanarConfiguration=2) and JPEG-compressed TIFFs (#14).

### New features

- Handle GDAL-style nodata values, so pixels marked as nodata are treated as transparent (#13).

### Bug fixes

- Fixed LZW decompression for files using LSB bit order by trying multiple decoder configurations (#14).

<!-- next-url -->
[Unreleased]: https://github.com/yutannihilation/geotiff-to-pmtiles/compare/v0.0.15...HEAD
[v0.0.15]: https://github.com/yutannihilation/geotiff-to-pmtiles/compare/v0.0.14...v0.0.15
[v0.0.14]: https://github.com/yutannihilation/geotiff-to-pmtiles/compare/v0.0.13...v0.0.14
[v0.0.13]: https://github.com/yutannihilation/geotiff-to-pmtiles/compare/v0.0.12...v0.0.13
[v0.0.12]: https://github.com/yutannihilation/geotiff-to-pmtiles/compare/v0.0.11...v0.0.12
[v0.0.11]: https://github.com/yutannihilation/geotiff-to-pmtiles/compare/v0.0.10...v0.0.11
