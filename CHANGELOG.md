# Changelog

<!-- next-header -->
## [Unreleased] (ReleaseDate)

### Breaking changes

- The default resampling method is now `average` instead of `bilinear`. Tiles at zoom levels where the source is downsampled change; tiles where it is upsampled do not, except on the seam between adjacent inputs. Pass `--resampling bilinear` to get the previous output.
- PROJ is replaced with `epsg-utils` and `proj4rs`.
  - Inputs whose datum shift to WGS 84 is unknown (e.g. NAD27, ED50) are now an error. Specify the shift with `--src-crs`, e.g. `--src-crs "+proj=utm +zone=13 +ellps=clrk66 +units=m +towgs84=-8,160,176"`.
  - Some national datums (e.g. Tokyo Datum, OSGB36, CH1903+, Amersfoort) use a built-in approximate shift, and a note with its accuracy is printed. For datums that differ from WGS 84 by less than 2 m, such as NAD83(CSRS), the difference is ignored.
  - `--src-crs` accepts only EPSG codes and PROJ strings. WKT and CRS names are no longer supported.
  - Some deprecated EPSG codes, and geographic CRSs in grads (e.g. EPSG:4807), are no longer supported.
  - Equidistant Cylindrical on an ellipsoid (EPSG:4087, or `+proj=eqc` in a PROJ string) is an error, because `proj4rs` supports it only on a sphere and would misplace the image by up to about 25 km.
  - Miller Cylindrical on an ellipsoid (`+proj=mill` in a PROJ string) is an error for the same reason. Use `+proj=mill +R_A +datum=WGS84` for ESRI:54003.
- `--src-crs` now overrides the CRS of the input files. Previously, it was ignored if a file had one.
- Inputs that are not 8-bit (e.g. 16-bit integers or floats) are now scaled to 8 bits by the minimum and maximum of all input files instead of those of each TIFF tile or strip, which changes their colors. Unsigned 8-bit inputs are not affected.
- `--nodata` and the `GDAL_NODATA` tag are now compared with the original values in the input files instead of the ones scaled to 8 bits.
- Without `--nodata`, each input file is now compared with its own `GDAL_NODATA` tag. Files with different values are no longer an error. Files without the tag no longer use the value of the other files; pass `--nodata` to use one value for all files.

### New features

- Add `--range MIN,MAX` to choose the values that become 0 and 255 in the tiles for inputs that are not 8-bit.
- Add `--resampling average`, which averages all source pixels covered by each output pixel. It avoids aliasing at zoom levels where the source is downsampled and equals `bilinear` where the source is upsampled.

### Performance improvements

- TIFF chunks are now decoded in parallel, which makes the conversion of compressed files faster. Chunks that are needed again shortly after are no longer decoded again. ([#69](https://github.com/yutannihilation/geotiff-to-pmtiles/issues/69))
- All resampling methods are faster. In particular, `average` and `bilinear` take about half the time to render tiles. ([#70](https://github.com/yutannihilation/geotiff-to-pmtiles/issues/70))
- Less memory is used when there are many zoom levels. Encoded tiles are now written every 256 tiles instead of piling up until all lower zoom levels are finished, and the number of source pixels that are decoded at once is limited. ([#71](https://github.com/yutannihilation/geotiff-to-pmtiles/issues/71))

### Bug fixes

- Inputs that are not 8-bit no longer have visible seams between TIFF tiles or strips, and between input files.
- Nodata values that don't fit 8 bits (e.g. `-9999`, `65535` or `nan`) are now supported, and no longer affect the colors of other pixels. NaN is always transparent.
- In MinIsWhite files (`PhotometricInterpretation=0`), `--nodata` and the `GDAL_NODATA` tag are now compared with the original values. Previously, they were compared with the inverted ones, e.g. `255` made pixels with the value 0 transparent. If you passed an inverted value to `--nodata` because of this, pass the original one.
- An alpha band that is not 8-bit is no longer scaled together with the colors. In multi-band files that are not 8-bit, a band that is not tagged as alpha (e.g. near infrared) no longer makes pixels transparent, and alpha is also found in the 5th or a later band.
- Sparse files, in which some tiles or strips are missing, are now rejected with a clear error. They are not supported. Previously, the missing parts had random colors in uncompressed files, and compressed files failed while they were converted.
- PixelIsArea rasters, i.e. most GeoTIFFs, are no longer shifted by half a source pixel to the upper left (north-west). This changes the output of nearly all inputs. PixelIsPoint rasters and inputs georeferenced with a world file were already placed correctly.
- Output pixels are now sampled at their centers. Previously, each tile was stretched by 1 pixel, so the image was off by up to half an output pixel near the edges of a tile, and the pixels on both sides of an edge were the same. This changes the output of all inputs slightly. Rasters aligned to the tile grid no longer get nearly empty tiles next to their edges.
- `--resampling nearest` no longer leaves a transparent line where output pixels are exactly on an edge of the raster, e.g. at 180°W or 180°E for a global raster.
- Reprojection accuracy: the tile → source pixel mapping is now an adaptively refined bilinear grid instead of a 4-corner interpolation. Corner-only mapping was off by about 1 output pixel at z8, 4 px at z6 and 15–25 px at z4; the error is now kept at about 0.125 output pixels. Tiles at fine zoom levels are unchanged.
- Tiles at low zoom levels are no longer missing for sources in a projected CRS (e.g. z0 and z1 for UTM). Only the parts of a tile that the CRS can't represent are left out. ([#50](https://github.com/yutannihilation/geotiff-to-pmtiles/issues/50))
- Sources in some projected CRSs (e.g. EPSG:2056, EPSG:3832) no longer appear a second time on the other side of the world at z0.
- Rasters in degrees (or Web Mercator) with longitudes above 180° or below -180°, e.g. from 0° to 360° or from 170° to 190°, are now converted completely. Previously, the part beyond the antimeridian was missing. If a raster crosses the antimeridian, the bounds in the PMTiles header are -180° to 180°. The default zoom levels now follow the actual extent of inputs on both sides of the antimeridian, instead of starting at z0. ([#56](https://github.com/yutannihilation/geotiff-to-pmtiles/issues/56))
- Rasters in a projected CRS that cross the antimeridian (e.g. EPSG:3832 from 170° to 190°, or UTM zones 1 and 60) or contain a pole (e.g. EPSG:3031) now get the right tiles, bounds and default zoom levels. Previously, the bounds covered the longitudes where the raster is not.
- The default zoom levels no longer start too low for rasters that reach beyond ±85.05° of latitude. The area beyond it, where there are no tiles, was taken into account.
- The bounds of rasters in a projected CRS now include the middle of the edges, not only the corners. Previously, tiles could be missing at an edge that is curved in Web Mercator.
- GeoTIFFs with a custom projection (without an EPSG code) are now a clear error. Previously, projected coordinates were treated as degrees.
- GeoTIFFs with YCbCr color (mostly JPEG-compressed) are now converted with correct colors. Previously, Y, Cb and Cr were treated as R, G and B. Uncommon kinds of YCbCr that cannot be converted are an error.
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
[Unreleased]: https://github.com/yutannihilation/geotiff-to-pmtiles/compare/v0.0.14...HEAD
[v0.0.14]: https://github.com/yutannihilation/geotiff-to-pmtiles/compare/v0.0.13...v0.0.14
[v0.0.13]: https://github.com/yutannihilation/geotiff-to-pmtiles/compare/v0.0.12...v0.0.13
[v0.0.12]: https://github.com/yutannihilation/geotiff-to-pmtiles/compare/v0.0.11...v0.0.12
[v0.0.11]: https://github.com/yutannihilation/geotiff-to-pmtiles/compare/v0.0.10...v0.0.11
