use tiff::decoder::Decoder;
use tiff::tags::Tag;

use super::{
    Bounds, Crs, EARTH_RADIUS, GeoTransform, Georef, ORIGIN_SHIFT, Pt, TILE_SIZE, TileBounds,
    TileMapping, WORLD_WIDTH, lerp, nearest_x,
};

// Well-known TIFF/GeoTIFF tag IDs not defined in the `tiff` crate.
pub(crate) const TAG_PLANAR_CONFIGURATION: Tag = Tag::Unknown(284);
const TAG_MODEL_PIXEL_SCALE: Tag = Tag::Unknown(33550);
const TAG_MODEL_TIEPOINT: Tag = Tag::Unknown(33922);
const TAG_MODEL_TRANSFORMATION: Tag = Tag::Unknown(34264);
const TAG_GEO_KEY_DIRECTORY: Tag = Tag::Unknown(34735);
const TAG_GDAL_NODATA: Tag = Tag::Unknown(42113);

/// Number of points per edge of a raster in [`source_bounds_merc`].
const EDGE_STEPS: usize = 64;

/// How far inside of the edge [`source_bounds_merc`] follows it, as a fraction of the
/// distance to the center.
const EDGE_INSET: f64 = 1e-3;

/// `y` in Web Mercator that is about 12 km from the pole. The longitude can be meaningless
/// from there: at the pole itself, or where a datum shift moves it by a large angle.
const NEAR_POLE_Y: f64 = 7.0 * EARTH_RADIUS;

/// Bounds of a raster in Web Mercator. `x` can be outside
/// of the world, e.g. if the longitudes of the raster are from 170° to 190°.
///
/// Most projected CRSs return longitudes within ±180°, which jump where the raster crosses
/// the antimeridian. They are made continuous by following the edge of the raster, slightly
/// inside of it: if a pole is on the edge, the longitude jumps by 180° there. If that
/// is impossible because the raster contains a pole, or if it goes around the world, the
/// bounds are the whole width of the world.
pub(crate) fn source_bounds_merc(
    georef: &Georef,
    width: usize,
    height: usize,
) -> Result<Bounds, Box<dyn std::error::Error>> {
    let crs = &georef.source_crs;
    let wraps = crs.wraps_longitudes();
    // Without wrapping, the edges are parallel to meridians and parallels, or the raster is
    // rotated. The corners are the extremes in both cases.
    let steps = if wraps { EDGE_STEPS } else { 1 };
    // Corner coordinates in raster pixel space, adjusted for pixel-is-point/pixel-is-area offset.
    let (left, top) = (georef.raster_offset, georef.raster_offset);
    let (right, bottom) = (left + width as f64, top + height as f64);
    let corners =
        [(left, top), (right, top), (right, bottom), (left, bottom)].map(|(x, y)| Pt { x, y });

    let center = lerp(corners[0], corners[2], 0.5);
    let inset = |p: Pt| lerp(p, center, EDGE_INSET);
    let to_web_mercator = |p: Pt| {
        let p = georef.forward.apply(p);
        crs.to_web_mercator(p.x, p.y)
    };

    let mut bounds = Bounds::EMPTY;
    // On the path inside of the edge
    let mut first_and_last_x = None;
    for (i, step) in (0..4).flat_map(|i| (0..steps).map(move |step| (i, step))) {
        let t = step as f64 / steps as f64;
        let p = lerp(corners[i], corners[(i + 1) % 4], t);
        let (mut x, y) = match to_web_mercator(p) {
            Ok(p) => p,
            Err(e) if step == 0 => return Err(e),
            Err(_) => continue,
        };
        if wraps {
            let (inner_x, _) = to_web_mercator(inset(p)).unwrap_or((x, y));
            let (first, last) = first_and_last_x.unwrap_or((inner_x, inner_x));
            let inner_x = nearest_x(inner_x, last);
            first_and_last_x = Some((first, inner_x));
            x = if y.abs() > NEAR_POLE_Y {
                inner_x
            } else {
                nearest_x(x, inner_x)
            };
        }
        bounds = bounds.union(Bounds::of_points([Pt { x, y }]));
    }
    if !wraps {
        return Ok(bounds);
    }

    let (first, last) = first_and_last_x.expect("the corners are on the path");
    // Around a pole, the longitude doesn't come back to where it started.
    let is_closed = (last - first).abs() < ORIGIN_SHIFT;
    let mut all_longitudes = !is_closed || bounds.max_x - bounds.min_x >= WORLD_WIDTH;
    for pole_y in [-f64::MAX, f64::MAX] {
        if contains_pole(georef, pole_y, inset(corners[0]), inset(corners[2]))? {
            all_longitudes = true;
            let edge_y = ORIGIN_SHIFT.copysign(pole_y);
            bounds.min_y = bounds.min_y.min(edge_y);
            bounds.max_y = bounds.max_y.max(edge_y);
        }
    }
    if all_longitudes {
        bounds.min_x = -ORIGIN_SHIFT;
        bounds.max_x = ORIGIN_SHIFT;
    }
    Ok(bounds)
}

/// Extent of a pixel along x in Web Mercator, at the center of a raster.
pub(crate) fn pixel_width_merc(
    georef: &Georef,
    width: usize,
    height: usize,
) -> Result<f64, Box<dyn std::error::Error>> {
    let crs = &georef.source_crs;
    let (column, row) = (width as f64 / 2.0, height as f64 / 2.0);
    let merc_x = |x, y| {
        let p = georef.forward.apply(Pt { x, y });
        crs.to_web_mercator(p.x, p.y).map(|(x, _)| x)
    };
    let center = merc_x(column, row)?;
    let distance = |x| {
        let x = if crs.wraps_longitudes() {
            nearest_x(x, center)
        } else {
            x
        };
        (x - center).abs()
    };
    // A step to the next row also moves along x if the raster is rotated.
    Ok(distance(merc_x(column + 1.0, row)?) + distance(merc_x(column, row + 1.0)?))
}

/// Whether the pole at `pole_y` in Web Mercator is inside of a rectangle in raster pixels.
///
/// This is false if the pole is a line in the projection. Such a raster has only the
/// longitudes that its edge has.
fn contains_pole(
    georef: &Georef,
    pole_y: f64,
    upper_left: Pt,
    lower_right: Pt,
) -> Result<bool, Box<dyn std::error::Error>> {
    // In pixels
    const TOLERANCE: f64 = 1e-3;
    let inverse = georef.forward.invert()?;
    let mut first = None;
    for lon in [-90.0, 0.0, 120.0] {
        let x = lon / 180.0 * ORIGIN_SHIFT;
        let Ok((x, y)) = georef.source_crs.web_mercator_to_crs(x, pole_y) else {
            return Ok(false);
        };
        let p = inverse.apply(Pt { x, y });
        let first = *first.get_or_insert(p);
        let is_inside = (upper_left.x..lower_right.x).contains(&p.x)
            && (upper_left.y..lower_right.y).contains(&p.y);
        if !is_inside || (p.x - first.x).hypot(p.y - first.y) > TOLERANCE {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Build the tile → source raster mapping for one output tile.
///
/// The tile is an axis-aligned rectangle in Web Mercator, so a UV position is
/// first placed linearly inside `bounds`, then reprojected into the source CRS
/// and mapped to raster pixels with the inverse georeferencing transform.
/// [`TileMapping::refine`] evaluates this exact mapping at as many control
/// points as needed to keep the interpolation error within `max_error_out_px`.
///
/// Parts of the tile that the source CRS can't represent are left out.
///
/// `bounds` can be outside of the world only if the source CRS has coordinates there, i.e.
/// not if [`Crs::wraps_longitudes`].
pub(crate) fn tile_mapping_in_georef_raster(
    georef: &Georef,
    bounds: &TileBounds,
    max_error_out_px: f64,
) -> Result<TileMapping, Box<dyn std::error::Error>> {
    let inverse = georef.forward.invert()?;
    let ul = bounds.ul;
    let width = bounds.ur.x - bounds.ul.x;
    let height = bounds.ll.y - bounds.ul.y;
    let mut mapping = TileMapping::refine(max_error_out_px, TILE_SIZE, |u, v| {
        let merc_x = ul.x + width * u;
        let merc_y = ul.y + height * v;
        let (sx, sy) = georef.source_crs.web_mercator_to_crs(merc_x, merc_y)?;
        Ok(inverse.apply(Pt { x: sx, y: sy }))
    })?;

    // Far from the area of the CRS, a cell can get a position on the raster by mistake:
    // it may straddle the meridian where the projection is cut open, or the projection
    // may return the same coordinates for two places. Such a cell doesn't come back to
    // where it was. Coarser grids don't need the check: a cut can't meet the error target,
    // nor can a tile large enough to contain both of such places. At fine zoom levels, the
    // check could even drop good cells, which are not much larger than its rounding error.
    if mapping.cells() == TileMapping::MAX_CELLS {
        let half_cell = 0.5 / mapping.cells() as f64;
        mapping.retain_cells(|u, v, p| {
            let p = georef.forward.apply(p);
            georef
                .source_crs
                .to_web_mercator(p.x, p.y)
                .is_ok_and(|(merc_x, merc_y)| {
                    let (u2, v2) = ((merc_x - ul.x) / width, (merc_y - ul.y) / height);
                    (u2 - u).abs() <= half_cell && (v2 - v).abs() <= half_cell
                })
        });
        if !mapping.has_usable_cell() {
            return Err("tile is outside of the area of the source CRS".into());
        }
    }
    Ok(mapping)
}

/// Open a TIFF once and extract dimensions, georeferencing, and GDAL_NODATA.
pub(crate) fn read_source_metadata(
    path: std::path::PathBuf,
    src_crs: Option<&Crs>,
) -> Result<super::SourceMetadata, Box<dyn std::error::Error>> {
    let file = std::fs::File::open(&path)?;
    let mut decoder = Decoder::new(std::io::BufReader::new(file))?;

    let (w, h) = decoder.dimensions()?;

    let gdal_nodata = decoder.get_tag_ascii_string(TAG_GDAL_NODATA).ok();

    let georef = read_georef_from_decoder(&mut decoder, src_crs, &path)?;

    Ok(super::SourceMetadata {
        path,
        width: w as usize,
        height: h as usize,
        georef,
        gdal_nodata,
    })
}

fn read_georef_from_decoder<R: std::io::Read + std::io::Seek>(
    decoder: &mut Decoder<R>,
    src_crs: Option<&Crs>,
    path: &std::path::Path,
) -> Result<Georef, Box<dyn std::error::Error>> {
    let geokey_directory: Option<Vec<u16>> = decoder
        .get_tag_u32_vec(TAG_GEO_KEY_DIRECTORY)
        .ok()
        .map(|v| v.iter().map(|&x| x as u16).collect());

    let raster_type = geokey_directory
        .as_deref()
        .and_then(|data| geokey_short(data, 1025));
    let embedded_epsg = geokey_directory.as_deref().map(source_epsg_from_geokeys);

    let source_crs = match (src_crs, embedded_epsg) {
        (Some(src_crs), embedded_epsg) => {
            if let Some(Ok(code)) = embedded_epsg
                && src_crs.name() != format!("EPSG:{code}")
            {
                eprintln!(
                    "warning: {}: --src-crs overrides the CRS of the file (EPSG:{code})",
                    path.display()
                );
            }
            src_crs.clone()
        }
        (None, Some(code)) => Crs::from_epsg(code?.into())?,
        (None, None) => {
            return Err(
                "GeoKeyDirectoryTag is missing. Provide --src-crs (e.g. --src-crs EPSG:4326)."
                    .into(),
            );
        }
    };

    let mut used_tfw = false;
    // Prefer explicit GeoTIFF transform tags, then fallback to adjacent world file.

    let model_transformation: Option<Vec<f64>> =
        decoder.get_tag_f64_vec(TAG_MODEL_TRANSFORMATION).ok();
    let pixel_scale: Option<Vec<f64>> = decoder.get_tag_f64_vec(TAG_MODEL_PIXEL_SCALE).ok();
    let tie_points: Option<Vec<f64>> = decoder.get_tag_f64_vec(TAG_MODEL_TIEPOINT).ok();

    let forward = if let Some(matrix) = model_transformation {
        if matrix.len() < 16 {
            return Err("ModelTransformationTag must contain 16 values".into());
        }
        GeoTransform::Affine {
            t0: matrix[0],
            t1: matrix[1],
            t2: matrix[3],
            t3: matrix[4],
            t4: matrix[5],
            t5: matrix[7],
        }
    } else if let (Some(pixel_scale), Some(tie_points)) = (pixel_scale, tie_points) {
        if pixel_scale.len() < 2 {
            return Err("ModelPixelScaleTag must contain at least two values".into());
        }
        if tie_points.len() < 6 {
            return Err("ModelTiepointTag must contain at least one tie point".into());
        }
        GeoTransform::TiePointAndPixelScale {
            raster_x: tie_points[0],
            raster_y: tie_points[1],
            model_x: tie_points[3],
            model_y: tie_points[4],
            scale_x: pixel_scale[0],
            scale_y: pixel_scale[1],
        }
    } else if let Some(tfw_transform) = read_world_file_transform(path)? {
        used_tfw = true;
        tfw_transform
    } else {
        return Err(
            "No georeferencing transform found. Expected ModelTransformationTag, ModelPixelScaleTag+ModelTiepointTag, or adjacent .tfw file."
                .into(),
        );
    };

    // RasterType=PixelIsPoint (or world-file semantics) is modeled via half-pixel shift.
    let raster_offset = if used_tfw || raster_type == Some(2) {
        -0.5
    } else {
        0.0
    };

    Ok(Georef {
        source_crs,
        forward,
        raster_offset,
    })
}

fn read_world_file_transform(
    path: &std::path::Path,
) -> Result<Option<GeoTransform>, Box<dyn std::error::Error>> {
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return Ok(None);
    };
    let Some(parent) = path.parent() else {
        return Ok(None);
    };

    let candidates = [
        parent.join(format!("{stem}.tfw")),
        parent.join(format!("{stem}.TFW")),
        parent.join(format!("{stem}.tifw")),
        parent.join(format!("{stem}.TIFW")),
    ];

    let world_file = match candidates.into_iter().find(|p| p.is_file()) {
        Some(p) => p,
        None => return Ok(None),
    };

    let content = std::fs::read_to_string(&world_file)?;
    let values = content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::parse::<f64>)
        .collect::<Result<Vec<_>, _>>()?;

    if values.len() != 6 {
        return Err(format!(
            "invalid world file '{}': expected 6 numeric lines, got {}",
            world_file.display(),
            values.len()
        )
        .into());
    }

    let a = values[0];
    let d = values[1];
    let b = values[2];
    let e = values[3];
    let c = values[4];
    let f = values[5];

    Ok(Some(GeoTransform::Affine {
        t0: a,
        t1: b,
        t2: c,
        t3: d,
        t4: e,
        t5: f,
    }))
}

fn source_epsg_from_geokeys(data: &[u16]) -> Result<u16, Box<dyn std::error::Error>> {
    if data.len() < 4 {
        return Err("invalid GeoKeyDirectoryTag: too short".into());
    }
    let model_type = geokey_short(data, 1024);
    let geographic = geokey_short(data, 2048);
    let projected = geokey_short(data, 3072);

    if let Some(code) = projected.filter(|code| *code != 0 && *code != 32767) {
        return Ok(code);
    }
    // Do not fall back to the geographic CRS, which is only the base of the projection.
    if projected == Some(32767) || model_type == Some(1) {
        return Err(
            "the file has a custom projection without an EPSG code, which is not supported. Provide --src-crs with a PROJ string (`gdalsrsinfo -o proj4 <file>` shows the one of the file)."
                .into(),
        );
    }
    if let Some(code) = geographic.filter(|code| *code != 0 && *code != 32767) {
        return Ok(code);
    }

    Err(
        "could not infer source EPSG from GeoKeyDirectoryTag. Provide --src-crs (e.g. --src-crs EPSG:4326)."
            .into(),
    )
}

fn geokey_short(data: &[u16], target_key: u16) -> Option<u16> {
    if data.len() < 4 {
        return None;
    }
    let key_count = data[3] as usize;
    for chunk in data[4..].chunks(4).take(key_count) {
        if chunk.len() != 4 {
            continue;
        }
        let key_id = chunk[0];
        let tiff_tag_location = chunk[1];
        let count = chunk[2];
        let value_or_offset = chunk[3];
        if key_id == target_key && tiff_tag_location == 0 && count == 1 {
            return Some(value_or_offset);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resample::{tile_bounds_webmerc, web_mercator_to_lonlat, webmerc_to_tile};

    fn wgs84_georef() -> Georef {
        Georef {
            source_crs: Crs::parse("EPSG:4326").unwrap(),
            forward: GeoTransform::TiePointAndPixelScale {
                raster_x: 0.0,
                raster_y: 0.0,
                model_x: 20.0,
                model_y: 62.0,
                scale_x: 0.0005,
                scale_y: 0.0005,
            },
            raster_offset: 0.0,
        }
    }

    /// Max interpolation error of `mapping` in output pixels over a dense sample.
    fn dense_error_out_px(georef: &Georef, bounds: &TileBounds, mapping: &TileMapping) -> f64 {
        let inverse = georef.forward.invert().unwrap();
        let ul = mapping.point(0, 0);
        let ur = mapping.point(mapping.cells(), 0);
        let ll = mapping.point(0, mapping.cells());
        let scale = (ur.x - ul.x)
            .hypot(ur.y - ul.y)
            .min((ll.x - ul.x).hypot(ll.y - ul.y))
            / TILE_SIZE as f64;
        let mut worst = 0.0_f64;
        for j in 0..=128 {
            for i in 0..=128 {
                let (u, v) = (i as f64 / 128.0, j as f64 / 128.0);
                let mx = bounds.ul.x + (bounds.ur.x - bounds.ul.x) * u;
                let my = bounds.ul.y + (bounds.ll.y - bounds.ul.y) * v;
                let (sx, sy) = georef.source_crs.web_mercator_to_crs(mx, my).unwrap();
                let exact = inverse.apply(Pt { x: sx, y: sy });
                let approx = mapping.eval(u, v);
                worst = worst.max((exact.x - approx.x).hypot(exact.y - approx.y) / scale);
            }
        }
        worst
    }

    fn lonlat_to_web_mercator(lon: f64, lat: f64) -> (f64, f64) {
        let wgs84 = Crs::parse("EPSG:4326").unwrap();
        wgs84.to_web_mercator(lon, lat).unwrap()
    }

    /// Bounds of the tile containing a Web Mercator position.
    fn tile_at(mx: f64, my: f64, z: u8) -> TileBounds {
        let (x, y) = webmerc_to_tile(mx, my, z);
        tile_bounds_webmerc(z, x, y)
    }

    fn helsinki_tile(z: u8) -> TileBounds {
        let (mx, my) = lonlat_to_web_mercator(24.9, 60.2);
        tile_at(mx, my, z)
    }

    #[test]
    fn custom_projection_does_not_fall_back_to_geographic_crs() {
        let header = |n| vec![1, 1, 0, n];
        let geographic = [2048, 0, 1, 4267];
        let epsg = |keys: &[[u16; 4]]| {
            let mut data = header(keys.len() as u16);
            data.extend(keys.iter().flatten());
            source_epsg_from_geokeys(&data).map_err(|e| e.to_string())
        };
        // User-defined ProjectedCSTypeGeoKey, as in USGS historical topographic maps
        let e = epsg(&[[1024, 0, 1, 1], geographic, [3072, 0, 1, 32767]]).unwrap_err();
        assert!(e.contains("custom projection"), "{e}");
        // Projected model type without ProjectedCSTypeGeoKey
        let e = epsg(&[[1024, 0, 1, 1], geographic]).unwrap_err();
        assert!(e.contains("custom projection"), "{e}");
        assert_eq!(epsg(&[[1024, 0, 1, 2], geographic]), Ok(4267));
        assert_eq!(epsg(&[[1024, 0, 1, 1], [3072, 0, 1, 6677]]), Ok(6677));
    }

    #[test]
    fn coarse_tile_is_refined_and_meets_error_target() {
        let georef = wgs84_georef();
        let bounds = helsinki_tile(4);
        let mapping = tile_mapping_in_georef_raster(&georef, &bounds, 0.125).unwrap();
        // Corner-only mapping is off by ~22 output px here; 16 cells bring it under 0.125.
        assert!(mapping.cells() >= 16, "cells = {}", mapping.cells());
        let err = dense_error_out_px(&georef, &bounds, &mapping);
        assert!(err <= 0.125, "error {err} output px");
    }

    #[test]
    fn fine_tile_keeps_corner_only_mapping() {
        let georef = wgs84_georef();
        let bounds = helsinki_tile(16);
        let mapping = tile_mapping_in_georef_raster(&georef, &bounds, 0.125).unwrap();
        assert_eq!(mapping.cells(), 1);
        let err = dense_error_out_px(&georef, &bounds, &mapping);
        assert!(err <= 0.125, "error {err} output px");
    }

    /// 100x100 px raster of 10 km centered on a Web Mercator position.
    fn georef_10km(crs: &str, mx: f64, my: f64) -> Georef {
        let source_crs = Crs::parse(crs).unwrap();
        let (x, y) = source_crs.web_mercator_to_crs(mx, my).unwrap();
        Georef {
            source_crs,
            forward: GeoTransform::TiePointAndPixelScale {
                raster_x: 50.0,
                raster_y: 50.0,
                model_x: x,
                model_y: y,
                scale_x: 100.0,
                scale_y: 100.0,
            },
            raster_offset: 0.0,
        }
    }

    /// Raster of 200x200 px whose upper-left and lower-right corners are at the given
    /// coordinates, in km for a projected CRS.
    fn georef_km(crs: &str, (left, top): (f64, f64), (right, bottom): (f64, f64)) -> Georef {
        // 1000 m per km, 200 px
        let scale = ((right - left) * 5.0, (top - bottom) * 5.0);
        Georef::north_up(crs, (left * 1000.0, top * 1000.0), scale)
    }

    /// [`source_bounds_merc`] in degrees: west, south, east, north.
    fn bounds_lonlat(georef: &Georef) -> [f64; 4] {
        let bounds = source_bounds_merc(georef, 200, 200).unwrap();
        let (west, south) = web_mercator_to_lonlat(bounds.min_x, bounds.min_y);
        let (east, north) = web_mercator_to_lonlat(bounds.max_x, bounds.max_y);
        [west, south, east, north]
    }

    /// Difference between longitudes that can be written in different ways, e.g. 190° and -170°.
    fn longitude_difference(a: f64, b: f64) -> f64 {
        ((a - b + 180.0).rem_euclid(360.0) - 180.0).abs()
    }

    #[test]
    fn bounds_are_continuous_across_the_antimeridian() {
        // x of a longitude in EPSG:3832 (Mercator, 150°E)
        let x = |lon: f64| (lon - 150.0).to_radians() * EARTH_RADIUS / 1000.0;
        let pdc = |west, east| georef_km("EPSG:3832", (x(west), 2000.0), (x(east), -2000.0));
        for (name, georef, west, east) in [
            ("3832", pdc(170.0, 190.0), 170.0, 190.0),
            ("3832, east of it", pdc(185.0, 190.0), 185.0, 190.0),
            ("3832, wider than 180°", pdc(-20.0, 320.0), -20.0, 320.0),
            // Around the world. Half a pixel more must not matter.
            ("3832, world", pdc(-30.0, 330.0), -30.0, 330.0),
            ("3832, beyond", pdc(-30.9, 330.9), -180.0, 180.0),
            // 200-400 km from the central meridian, 0-500 km north. Expected values are from PROJ.
            (
                "UTM 60",
                georef_km("EPSG:32660", (700.0, 500.0), (900.0, 0.0)),
                178.79705,
                180.60345,
            ),
            (
                "UTM 1",
                georef_km("EPSG:32601", (100.0, 500.0), (300.0, 0.0)),
                -180.60345,
                -178.79705,
            ),
            // Polar, next to the pole
            (
                "3031",
                georef_km("EPSG:3031", (-500.0, -100.0), (500.0, -1100.0)),
                180.0 - 78.69007,
                180.0 + 78.69007,
            ),
            // The pole is at a corner.
            (
                "3413",
                georef_km("EPSG:3413", (-1000.0, 1000.0), (0.0, 0.0)),
                -225.0,
                -135.0,
            ),
        ] {
            let [w, _, e, _] = bounds_lonlat(&georef);
            assert!(
                longitude_difference(w, west) < 1e-4 && (e - w - (east - west)).abs() < 1e-4,
                "{name}: {w} to {e}"
            );
        }
    }

    #[test]
    fn pixel_width_is_not_affected_by_the_antimeridian() {
        // 0.1° per pixel, centered on 180°
        let x = |lon: f64| (lon - 150.0).to_radians() * EARTH_RADIUS / 1000.0;
        let georef = georef_km("EPSG:3832", (x(170.0), 2000.0), (x(190.0), -2000.0));
        let width = pixel_width_merc(&georef, 200, 200).unwrap();
        assert!((width / WORLD_WIDTH * 360.0 - 0.1).abs() < 1e-9, "{width}");
    }

    #[test]
    fn bounds_with_a_pole_on_the_edge_are_half_of_the_world() {
        for crs in ["EPSG:3413", "EPSG:3031"] {
            // In the middle of an edge, and elsewhere
            for (a, b) in [(-1000.0, 1000.0), (-700.0, 1300.0)] {
                for (upper_left, lower_right) in [
                    ((a, 0.0), (b, -2000.0)),
                    ((a, 2000.0), (b, 0.0)),
                    ((0.0, b), (2000.0, a)),
                    ((-2000.0, b), (0.0, a)),
                ] {
                    let georef = georef_km(crs, upper_left, lower_right);
                    let [w, _, e, _] = bounds_lonlat(&georef);
                    assert!(
                        (e - w - 180.0).abs() < 1e-4,
                        "{crs} {upper_left:?} {lower_right:?}: {w} to {e}"
                    );
                }
            }
        }
    }

    #[test]
    fn bounds_from_pole_to_pole_are_continuous_if_the_poles_are_lines() {
        for (lon_0, shift) in [
            (10.0, "+nadgrids=@null"),
            (150.0, "+nadgrids=@null"),
            (180.0, "+nadgrids=@null"),
            (0.0, "+towgs84=-146,507,680"),
            (150.0, "+towgs84=-146,507,680"),
        ] {
            let crs = format!("+proj=eqc +lon_0={lon_0} +R=6378137 {shift}");
            let km = |degrees: f64| degrees.to_radians() * EARTH_RADIUS / 1000.0;
            for (west, east) in [(-100.0, 100.0), (-170.0, -20.0), (-180.0, 180.0)] {
                for (north, south) in [(90.0, -90.0), (90.0, 10.0), (-10.0, -90.0)] {
                    let georef = georef_km(&crs, (km(west), km(north)), (km(east), km(south)));
                    let [w, _, e, _] = bounds_lonlat(&georef);
                    let name = format!("{crs} {west} to {east}, {north} to {south}");
                    // A datum shift moves longitudes by several degrees near the poles.
                    let tolerance = if shift.starts_with("+towgs84") {
                        8.0
                    } else {
                        1e-4
                    };
                    assert!(
                        (e - w - (east - west)).abs() < 2.0 * tolerance,
                        "{name}: {w} to {e}"
                    );
                    if east - west < 360.0 {
                        assert!(
                            longitude_difference(w, west + lon_0) < tolerance,
                            "{name}: {w} to {e}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn bounds_include_the_middle_of_the_edges() {
        // The top edge is closest to the pole in the middle. Expected values are from PROJ.
        let georef = georef_km("EPSG:3413", (-500.0, -100.0), (500.0, -1100.0));
        let [_, south, _, north] = bounds_lonlat(&georef);
        assert!((north - 89.07689).abs() < 1e-4, "{north}");
        assert!((south - 78.87943).abs() < 1e-4, "{south}");
    }

    #[test]
    fn bounds_of_a_raster_around_a_pole_are_all_longitudes() {
        for (crs, center, north) in [
            ("EPSG:3031", (0.0, 0.0), false),
            ("EPSG:3413", (0.0, 0.0), true),
            // The pole is not in the center
            ("EPSG:3413", (900.0, -950.0), true),
            // 1 px from the edge
            ("EPSG:3413", (990.0, 0.0), true),
            // Lambert azimuthal equal-area
            ("EPSG:3575", (0.0, 300.0), true),
            // Lambert conic, which has a gap behind the pole
            ("EPSG:3347", (6200.0, 5600.0), true),
        ] {
            let (x, y) = center;
            let georef = georef_km(crs, (x - 1000.0, y + 1000.0), (x + 1000.0, y - 1000.0));
            let [w, s, e, n] = bounds_lonlat(&georef);
            assert!(
                (w + 180.0).abs() < 1e-9 && (e - 180.0).abs() < 1e-9,
                "{crs}"
            );
            let (pole, other) = if north { (n, s) } else { (-s, -n) };
            assert!(
                pole > 85.05 && (60.0..85.0).contains(&other),
                "{crs}: {s} to {n}"
            );
        }
    }

    #[test]
    fn low_zoom_tiles_are_mapped_only_where_the_raster_is() {
        for (crs, lon, lat) in [
            // Can't project all points of the tile
            ("EPSG:32654", 141.1, 36.1),
            ("EPSG:27700", -2.1, 53.1),
            // Returns the same coordinates for the antipode
            ("EPSG:2056", 7.5, 46.8),
            // Cut open at 30°W, where a cell spans the whole raster
            ("EPSG:3832", 150.1, 10.1),
        ] {
            let (mx, my) = lonlat_to_web_mercator(lon, lat);
            let georef = georef_10km(crs, mx, my);
            for z in 0..=3 {
                let bounds = tile_at(mx, my, z);
                let mapping = tile_mapping_in_georef_raster(&georef, &bounds, 0.125)
                    .unwrap_or_else(|e| panic!("{crs} z{z}: {e}"));

                // The center of the raster is where it should be.
                let u = (mx - bounds.ul.x) / (bounds.ur.x - bounds.ul.x);
                let v = (my - bounds.ul.y) / (bounds.ll.y - bounds.ul.y);
                let (ci, cj) = (mapping.cell_index(u), mapping.cell_index(v));
                assert!(mapping.is_usable(ci, cj), "{crs} z{z}");
                let p = mapping.eval(u, v);
                let out_px =
                    (bounds.ur.x - bounds.ul.x) / TILE_SIZE as f64 / 100.0 * lat.to_radians().cos();
                let err = (p.x - 50.0).hypot(p.y - 50.0) / out_px;
                assert!(err <= 0.125, "{crs} z{z}: error {err} output px");

                // No cell far from there touches the raster.
                let n = mapping.cells();
                for j in 0..n {
                    for i in 0..n {
                        if !mapping.is_usable(i, j) || i.abs_diff(ci) <= 1 && j.abs_diff(cj) <= 1 {
                            continue;
                        }
                        let c = mapping.corners(i, j);
                        let touches = |f: fn(&Pt) -> f64| {
                            c.iter().any(|p| f(p) <= 100.0) && c.iter().any(|p| f(p) >= 0.0)
                        };
                        assert!(
                            !(touches(|p| p.x) && touches(|p| p.y)),
                            "{crs} z{z}: cell ({i}, {j}) of {n} touches the raster"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn world_tile_of_global_raster_meets_error_target() {
        let georef = Georef {
            forward: GeoTransform::TiePointAndPixelScale {
                raster_x: 0.0,
                raster_y: 0.0,
                model_x: -180.0,
                model_y: 90.0,
                scale_x: 0.1,
                scale_y: 0.1,
            },
            ..wgs84_georef()
        };
        let bounds = tile_bounds_webmerc(0, 0, 0);
        let mapping = tile_mapping_in_georef_raster(&georef, &bounds, 0.125).unwrap();
        let n = mapping.cells();
        assert_eq!(mapping.usable_cells().count(), n * n);
        let err = dense_error_out_px(&georef, &bounds, &mapping);
        assert!(err <= 0.125, "error {err} output px");
    }
}
