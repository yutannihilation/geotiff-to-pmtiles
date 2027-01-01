"""Make inputs for tests/gdal.rs, convert them with GDAL, and compare the tiles with ours.

It runs in a Docker image of GDAL, in a directory for the case:

    compare.py make CASE      # writes input.tif and gdal.pmtiles, prints options for our CLI
    compare.py compare CASE   # compares ours.pmtiles with gdal.pmtiles

GDAL warps the source only for the maximum zoom level, and makes the others from it, while we
render all of them from the source. So, the tiles are not the same. These are checked instead:

- bounds:   the bounds in the header
- tiles:    there are no tiles that GDAL doesn't have, and the ones that we lack are transparent
- coverage: the same pixels are transparent, except near the edges
- shift:    the image is at the same position
- stretch:  the image has the same scale within a tile (only in the case `stretch`, because this
            doesn't depend on the input)
- colour:   the colours are the same, apart from what the shift and the stretch explain
"""

import json
import re
import sys

import numpy as np
from osgeo import gdal, osr

gdal.UseExceptions()

TILE_SIZE = 512
# Output pixels. Both we and GDAL approximate the reprojection with an error up to 0.125.
MAX_SHIFT = 0.25
MAX_STRETCH = 0.25
# Mean difference of 8-bit values
MAX_COLOUR = 1.0
# While we have the bug of `stretch`, some pixels get the source pixel next to the one of GDAL.
MAX_COLOUR_NEAREST = 2.0
# Ratio of the pixels
MAX_COVERAGE = 0.001
# Output pixels. GDAL's bounds can be larger for rotated images.
MAX_BOUNDS = 8.0


def pattern(width, height, wavelength=40):
    """Smooth waves, which show a shift even if it is a fraction of a pixel. Blue is a ramp, so
    that a shift by a wavelength is not missed."""
    y, x = np.mgrid[0:height, 0:width] + 0.5
    red = 127 + 100 * np.sin(2 * np.pi * x / wavelength)
    green = 127 + 100 * np.sin(2 * np.pi * y / wavelength)
    blue = 20 + 100 * (x / width + y / height)
    return np.stack([red, green, blue]).round()


def write(path, pixels, geotransform, epsg, dtype=gdal.GDT_Byte, options=(), nodata=None,
          mask=None, metadata=None):
    bands, height, width = pixels.shape
    dataset = gdal.GetDriverByName("GTiff").Create(
        path, width, height, bands, dtype, ["INTERLEAVE=PIXEL", *options])
    srs = osr.SpatialReference()
    srs.ImportFromEPSG(epsg)
    # This must be the first one to have an effect on how the geotransform is written.
    dataset.SetMetadata(metadata or {})
    dataset.SetProjection(srs.ExportToWkt())
    dataset.SetGeoTransform(geotransform)
    if nodata is not None:
        dataset.GetRasterBand(1).SetNoDataValue(nodata)
    if mask is not None:
        with gdal.config_option("GDAL_TIFF_INTERNAL_MASK", "YES"):
            dataset.CreateMaskBand(gdal.GMF_PER_DATASET)
        dataset.GetRasterBand(1).GetMaskBand().WriteArray(mask)
    dataset.WriteArray(pixels)
    dataset.Close()


def centered(x, y, resolution, size=600):
    """Geotransform of a north-up square raster"""
    half = size / 2 * resolution
    return (x - half, resolution, 0, y + half, 0, -resolution)


SIZE = 600
RGB = pattern(SIZE, SIZE)
GRAY = (RGB[:1] + RGB[1:2]) / 2
# For the cases where the CRS doesn't matter: UTM zone 54N, 3 m per pixel
UTM = (centered(382000, 3951000, 3), 32654)
# 0 to 15. The waves are long because the steps between the values are not smooth.
GRAY_4_BITS = pattern(SIZE, SIZE, 120)[:2].mean(axis=0, keepdims=True) // 16
HOLE = np.zeros((SIZE, SIZE), dtype=bool)
HOLE[200:300, 200:400] = True
OPAQUE = np.where(HOLE, 0, 255)
WITH_HOLE = np.where(HOLE, 0, RGB)
ALPHA = ["PHOTOMETRIC=RGB", "ALPHA=YES"]


def rotated():
    (x, _, _, y, _, _), epsg = UTM
    cos, sin = 3 * np.cos(0.5), 3 * np.sin(0.5)
    return (x, cos, sin, y, sin, -cos), epsg


# Arguments of write()
CASES = {
    "utm": (RGB, *UTM),
    "geographic": (RGB, centered(139.3, 35.7, 0.001), 4326),
    "web_mercator": (RGB, centered(15550000, 4250000, 7), 3857),
    # CH1903+ / LV95
    "datum_shift": (RGB, centered(2600000, 1200000, 3), 2056),
    # ETRS89 / LAEA Europe
    "lambert": (RGB, centered(4321000, 3210000, 20), 3035),
    # NAD83 / New York Long Island
    "us_survey_feet": (RGB, centered(990000, 200000, 10), 2263),
    # Around Greenland. The pole is not included.
    "polar": (RGB, centered(0, -1600000, 500), 3413),
    "world": (pattern(720, 360, 120), (-180, 0.5, 0, 90, 0, -0.5), 4326),
    "world_0_to_360": (pattern(720, 360, 120), (0, 0.5, 0, 90, 0, -0.5), 4326),
    "antimeridian": (pattern(SIZE, SIZE, 300), centered(180, 0, 1 / 30), 4326),
    # WGS 84 / PDC Mercator
    "antimeridian_projected": (pattern(SIZE, SIZE, 300), centered(3339584, 0, 3000), 3832),
    "pixel_is_point": (RGB, centered(382000, 3951000, 30), 32654, gdal.GDT_Byte, [], None, None,
                       {"AREA_OR_POINT": "Point"}),
    "rotated": (RGB, *rotated()),
    "south_up": (RGB, (381100, 3, 0, 3950100, 0, 3), 32654),
    "non_square_pixels": (RGB, (381100, 3, 0, 3951900, 0, -9), 32654),
    "gray": (GRAY, *UTM),
    "gray_alpha": (np.stack([GRAY[0], OPAQUE]), *UTM, gdal.GDT_Byte, ["ALPHA=YES"]),
    "rgba": (np.stack([*RGB, OPAQUE]), *UTM, gdal.GDT_Byte, ALPHA),
    "nodata": (WITH_HOLE, *UTM, gdal.GDT_Byte, [], 0),
    "min_is_white": (GRAY, *UTM, gdal.GDT_Byte, ["PHOTOMETRIC=MINISWHITE"]),
    "jpeg_ycbcr": (RGB, *UTM, gdal.GDT_Byte,
                   ["COMPRESS=JPEG", "PHOTOMETRIC=YCBCR", "JPEG_QUALITY=95", "TILED=YES"]),
    "lzw_predictor_tiled": (RGB, *UTM, gdal.GDT_Byte,
                            ["COMPRESS=LZW", "PREDICTOR=2", "TILED=YES"]),
    "big_endian": (RGB, *UTM, gdal.GDT_Byte, ["ENDIANNESS=BIG"]),
    "cog": (RGB, *UTM),
    "nearest": (RGB, *UTM),
    "stretch": (RGB, *UTM),
    "internal_mask": (RGB, *UTM, gdal.GDT_Byte, [], None, OPAQUE),
    "rgb_and_extra_band": (np.stack([*RGB, GRAY[0]]), *UTM, gdal.GDT_Byte,
                           ["PHOTOMETRIC=RGB", "ALPHA=NO"]),
    "gray_and_extra_band": (np.stack([GRAY[0], RGB[0]]), *UTM, gdal.GDT_Byte,
                            ["PHOTOMETRIC=MINISBLACK", "ALPHA=NO"]),
    "four_bits": (GRAY_4_BITS, *UTM, gdal.GDT_Byte, ["NBITS=4"]),
    "sixteen_bits": (pattern(SIZE, SIZE)[2:] * 250, *UTM, gdal.GDT_UInt16),
    "sparse": (np.where(np.mgrid[0:SIZE, 0:SIZE].max(axis=0) < 256, 0, RGB), *UTM, gdal.GDT_Byte,
               ["TILED=YES", "SPARSE_OK=TRUE", "COMPRESS=DEFLATE"]),
}

# GDAL converts these instead of the same file as ours.
GDAL_INPUTS = {
    # GDAL uses a colour table for the tiles, which has no transparent colour.
    "min_is_white": (255 - GRAY, *UTM),
    # GDAL adds an alpha band, but PNG can't have 5 bands.
    "rgb_and_extra_band": (RGB, *UTM),
    # GDAL writes tiles of 2 bands + alpha, which are not an image of anything.
    "gray_and_extra_band": (GRAY, *UTM),
    # GDAL rounds the interpolated values to 4 bits.
    "four_bits": (GRAY_4_BITS * 17, *UTM),
}

# The values can differ by a linear function, as GDAL doesn't map them to 0..=255.
STRETCHED_VALUES = ["four_bits", "sixteen_bits"]


def read_header(path):
    file = gdal.VSIFOpenL(f"/vsipmtiles/{path}/pmtiles_header.json", "rb")
    header = json.loads(gdal.VSIFReadL(1, 1_000_000, file))
    gdal.VSIFCloseL(file)
    return header


def make(case):
    write("input.tif", *CASES[case])
    if case == "cog":
        gdal.Translate("cog.tif", "input.tif", format="COG",
                       creationOptions=["COMPRESS=DEFLATE", "BLOCKSIZE=128"]).Close()
        gdal.Rename("cog.tif", "input.tif")
    gdal_input = "input.tif"
    if case in GDAL_INPUTS:
        gdal_input = "gdal_input.tif"
        write(gdal_input, *GDAL_INPUTS[case])

    # Our default, `average`, is the same as bilinear where the source is upsampled.
    ours, gdals = ("nearest", "NEAREST") if case == "nearest" else ("average", "BILINEAR")
    source = gdal.Open(gdal_input)
    gdal.GetDriverByName("PMTiles").CreateCopy(
        "gdal.pmtiles", source, options=[f"BLOCKSIZE={TILE_SIZE}", f"RESAMPLING={gdals}"]).Close()

    header = read_header("gdal.pmtiles")
    min_zoom, max_zoom = header["min_zoom"], header["max_zoom"]
    if case == "nearest":
        # At the other zoom levels, which pixel is the nearest depends on how they are made.
        min_zoom = max_zoom
    print(f"--resampling={ours} --min-zoom={min_zoom} --max-zoom={max_zoom}")


def list_tiles(path):
    """{zoom: {(x, y): path}}"""
    tiles = {}
    for name in gdal.ReadDirRecursive(f"/vsipmtiles/{path}"):
        if match := re.fullmatch(r"(\d+)/(\d+)/(\d+)\.png", name):
            z, x, y = map(int, match.groups())
            tiles.setdefault(z, {})[x, y] = f"/vsipmtiles/{path}/{name}"
    return tiles


def read_tile(path):
    """Read a tile as RGBA. 16-bit values are divided by 257."""
    dataset = gdal.Open(path)
    assert dataset.GetRasterBand(1).GetColorTable() is None, f"{path} has a colour table"
    pixels = dataset.ReadAsArray(band_list=list(range(1, dataset.RasterCount + 1)))
    pixels = pixels.reshape(-1, *pixels.shape[-2:])
    assert pixels.shape[1:] == (TILE_SIZE, TILE_SIZE), f"{path} is {pixels.shape}"
    pixels = pixels / (257.0 if pixels.dtype == np.uint16 else 1.0)
    has_alpha = len(pixels) in (2, 4)
    colour = pixels[:-1] if has_alpha else pixels
    alpha = pixels[-1:] if has_alpha else np.full_like(pixels[:1], 255)
    return np.concatenate([np.broadcast_to(colour, (3, TILE_SIZE, TILE_SIZE)), alpha])


def erode(mask, pixels):
    for _ in range(pixels):
        p = np.pad(mask, 1, mode="edge")
        mask = mask & p[:-2, 1:-1] & p[2:, 1:-1] & p[1:-1, :-2] & p[1:-1, 2:]
    return mask


def fit(columns, values):
    """Least squares"""
    return np.linalg.lstsq(columns.T @ columns, columns.T @ values, rcond=None)[0]


def compare_zoom(case, ours, gdals):
    """Compare the tiles of a zoom level. Returns {check: (value, limit)}."""
    extra = len(ours.keys() - gdals.keys())
    missing = sum(read_tile(gdals[key])[3].any() for key in gdals.keys() - ours.keys())

    only_one = opaque = 0
    columns, differences, theirs = [], [], []
    v, u = (np.mgrid[0:TILE_SIZE, 0:TILE_SIZE] + 0.5) / TILE_SIZE - 0.5
    for key in sorted(ours.keys() & gdals.keys()):
        a, b = read_tile(ours[key]), read_tile(gdals[key])
        mask_a, mask_b = a[3] >= 128, b[3] >= 128
        opaque += mask_b.sum()
        only_one += (erode(mask_a, 2) & ~mask_b).sum() + (erode(mask_b, 2) & ~mask_a).sum()

        both = erode(mask_a & mask_b, 3)
        for band in range(3):
            # If our image is moved by `shift`, we have b(x - shift) = b(x) - shift * db/dx.
            dy, dx = np.gradient(b[band])
            columns.append(np.stack([-dx, -dy, -u * dx, -v * dy])[:, both].T)
            differences.append((a[band] - b[band])[both])
            theirs.append(b[band][both])

    results = {
        "tiles": (extra + missing, 0),
        "coverage": (only_one / max(opaque, 1), MAX_COVERAGE),
    }
    columns, differences = np.concatenate(columns), np.concatenate(differences)
    if len(differences) == 0:
        raise SystemExit("FAIL coverage: no pixel is opaque in both")
    if case in STRETCHED_VALUES:
        # Ours are a * b(x - shift) + c. Without these columns, a is 1 and c is 0.
        theirs = np.concatenate(theirs)
        columns = np.column_stack([columns, theirs, np.ones_like(theirs)])
    solution = fit(columns, differences)
    if case in STRETCHED_VALUES:
        solution[:4] /= 1 + solution[4]
    results["colour"] = (abs(differences - columns @ solution).mean(),
                         MAX_COLOUR_NEAREST if case == "nearest" else MAX_COLOUR)
    results["shift"] = (abs(solution[:2]).max(), MAX_SHIFT)
    if case == "stretch":
        results["stretch"] = (abs(solution[2:4]).max(), MAX_STRETCH)
    return results


def compare_bounds():
    """The largest difference of the bounds in output pixels"""
    header, gdal_header = read_header("ours.pmtiles"), read_header("gdal.pmtiles")
    pixels_per_degree = TILE_SIZE * 2 ** header["max_zoom"] / 360

    def bounds(h):
        west, south, east, north = (
            h[f"{key}_e7"] / 1e7 for key in ("min_lon", "min_lat", "max_lon", "max_lat"))
        if east > 180 or east < west:
            # Crosses the antimeridian. Ours are the whole width of the world.
            west, east = -180, 180
        # There are no tiles beyond it.
        limit = 85.0511287
        return np.array([west, max(south, -limit), east, min(north, limit)])

    return abs(bounds(header) - bounds(gdal_header)).max() * pixels_per_degree


def compare(case):
    ours, gdals = list_tiles("ours.pmtiles"), list_tiles("gdal.pmtiles")
    results = [("header", "bounds", (compare_bounds(), MAX_BOUNDS))]
    for z in sorted(gdals) if case != "nearest" else [max(gdals)]:
        for name, result in compare_zoom(case, ours.get(z, {}), gdals[z]).items():
            results.append((f"z{z}", name, result))

    failed = False
    for where, name, (value, limit) in results:
        failed |= value > limit
        status = "FAIL" if value > limit else "ok  "
        print(f"{status} {name} ({where}): {value:.4f}, limit: {limit}")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    {"make": make, "compare": compare}[sys.argv[1]](sys.argv[2])
