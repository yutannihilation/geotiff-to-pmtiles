use tiff::decoder::Decoder;
use tiff::tags::Tag;

use super::{Crs, GeoTransform, Georef, ORIGIN_SHIFT, Pt, TILE_SIZE, TileBounds, TileMapping};

// Well-known TIFF/GeoTIFF tag IDs not defined in the `tiff` crate.
pub(crate) const TAG_PLANAR_CONFIGURATION: Tag = Tag::Unknown(284);
const TAG_MODEL_PIXEL_SCALE: Tag = Tag::Unknown(33550);
const TAG_MODEL_TIEPOINT: Tag = Tag::Unknown(33922);
const TAG_MODEL_TRANSFORMATION: Tag = Tag::Unknown(34264);
const TAG_GEO_KEY_DIRECTORY: Tag = Tag::Unknown(34735);
const TAG_GDAL_NODATA: Tag = Tag::Unknown(42113);

pub(crate) fn source_corners_merc_georef(
    georef: &Georef,
    width: usize,
    height: usize,
) -> Result<[Pt; 4], Box<dyn std::error::Error>> {
    source_corners_merc_from_dims(georef, width, height)
}

fn source_corners_merc_from_dims(
    georef: &Georef,
    width: usize,
    height: usize,
) -> Result<[Pt; 4], Box<dyn std::error::Error>> {
    // Corner coordinates in raster pixel space, adjusted for pixel-is-point/pixel-is-area offset.
    let corners_px = [
        Pt {
            x: georef.raster_offset,
            y: georef.raster_offset,
        },
        Pt {
            x: width as f64 + georef.raster_offset,
            y: georef.raster_offset,
        },
        Pt {
            x: width as f64 + georef.raster_offset,
            y: height as f64 + georef.raster_offset,
        },
        Pt {
            x: georef.raster_offset,
            y: height as f64 + georef.raster_offset,
        },
    ];
    let corners_src = corners_px.map(|p| georef.forward.apply(p));
    // Reproject source CRS -> Web Mercator so tile covering math is done in one common space.
    let mut out = [Pt { x: 0.0, y: 0.0 }; 4];
    for (i, p) in corners_src.iter().enumerate() {
        let (x, y) = georef.source_crs.to_web_mercator(p.x, p.y)?;
        // Raster edges can be slightly outside of the world.
        let x = x.clamp(-ORIGIN_SHIFT, ORIGIN_SHIFT);
        out[i] = Pt { x, y };
    }
    Ok(out)
}

/// Build the tile → source raster mapping for one output tile.
///
/// The tile is an axis-aligned rectangle in Web Mercator, so a UV position is
/// first placed linearly inside `bounds`, then reprojected into the source CRS
/// and mapped to raster pixels with the inverse georeferencing transform. Pixel
/// centers are at integer coordinates for all raster types, as the samplers expect.
/// [`TileMapping::refine`] evaluates this exact mapping at as many control
/// points as needed to keep the interpolation error within `max_error_out_px`.
///
/// Parts of the tile that the source CRS can't represent are left out.
pub(crate) fn tile_mapping_in_georef_raster(
    georef: &Georef,
    bounds: &TileBounds,
    max_error_out_px: f64,
) -> Result<TileMapping, Box<dyn std::error::Error>> {
    let inverse = georef.forward.invert()?;
    let center_offset = georef.pixel_center_offset();
    let ul = bounds.ul;
    let width = bounds.ur.x - bounds.ul.x;
    let height = bounds.ll.y - bounds.ul.y;
    let mut mapping = TileMapping::refine(max_error_out_px, TILE_SIZE, |u, v| {
        let merc_x = ul.x + width * u;
        let merc_y = ul.y + height * v;
        let (sx, sy) = georef.source_crs.web_mercator_to_crs(merc_x, merc_y)?;
        let p = inverse.apply(Pt { x: sx, y: sy });
        Ok(Pt {
            x: p.x - center_offset,
            y: p.y - center_offset,
        })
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
            let p = georef.forward.apply(Pt {
                x: p.x + center_offset,
                y: p.y + center_offset,
            });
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
    use crate::resample::{tile_bounds_webmerc, webmerc_to_tile};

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
        let center_offset = georef.pixel_center_offset();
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
                let dx = exact.x - center_offset - approx.x;
                let dy = exact.y - center_offset - approx.y;
                worst = worst.max(dx.hypot(dy) / scale);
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
                let err = (p.x - 49.5).hypot(p.y - 49.5) / out_px;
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
                            c.iter().any(|p| f(p) <= 99.5) && c.iter().any(|p| f(p) >= -0.5)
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
        // Half a pixel of 10 degrees is larger than half a cell, so no cell would be usable
        // if the check of the cells ignored the offset of the pixel centers.
        for (degrees_per_px, raster_offset) in [(0.1, 0.0), (10.0, 0.0), (10.0, -0.5)] {
            let georef = Georef {
                forward: GeoTransform::TiePointAndPixelScale {
                    raster_x: raster_offset,
                    raster_y: raster_offset,
                    model_x: -180.0,
                    model_y: 90.0,
                    scale_x: degrees_per_px,
                    scale_y: degrees_per_px,
                },
                raster_offset,
                ..wgs84_georef()
            };
            let bounds = tile_bounds_webmerc(0, 0, 0);
            let mapping = tile_mapping_in_georef_raster(&georef, &bounds, 0.125).unwrap();
            let n = mapping.cells();
            assert_eq!(n, TileMapping::MAX_CELLS);
            assert_eq!(mapping.usable_cells().count(), n * n);
            let err = dense_error_out_px(&georef, &bounds, &mapping);
            assert!(err <= 0.125, "error {err} output px");
        }
    }
}
