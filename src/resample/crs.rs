//! Source CRS: resolves EPSG codes and PROJ strings, and transforms coordinates
//! to and from Web Mercator.

use std::f64::consts::{FRAC_PI_2, PI, TAU};
use std::sync::LazyLock;

use epsg_utils::crs::{AuthorityId, Crs as CrsDefinition, Datum, SingleCrs};
use proj4rs::Proj;

use super::datum_shifts::{DATUM_SHIFTS, DatumShift};
use super::wgs84_datums::WGS84_EQUIVALENT_DATUMS;

/// Radius of the Web Mercator sphere in metres.
pub(crate) const EARTH_RADIUS: f64 = 6378137.0;

/// The same as [`WGS84`], for CRSs with `+nadgrids=@null` (e.g. EPSG:3857). proj4rs
/// skips the datum step only if both sides are written in the same way, and that
/// step can flip 180° to -180°.
static WGS84_NULL_GRID: LazyLock<Proj> = LazyLock::new(|| {
    Proj::from_proj_string("+proj=longlat +datum=WGS84 +nadgrids=@null +no_defs")
        .expect("valid PROJ string")
});

static WGS84: LazyLock<Proj> = LazyLock::new(|| {
    Proj::from_proj_string("+proj=longlat +datum=WGS84 +no_defs").expect("valid PROJ string")
});

/// A CRS whose relation to WGS 84 is known.
///
/// Coordinates are easting/northing in the CRS's own unit, or longitude/latitude
/// in degrees.
#[derive(Clone)]
pub(crate) struct Crs {
    name: String,
    proj: Proj,
    /// WGS 84 longitude/latitude to transform `proj` from and to.
    wgs84: &'static Proj,
    wraps_longitudes: bool,
    approximate_shift: Option<ApproximateShift>,
}

/// A datum shift chosen by this tool, not by the user.
#[derive(Clone)]
struct ApproximateShift {
    datum_name: String,
    shift: &'static DatumShift,
}

impl Crs {
    /// Parse a user-specified CRS, either `EPSG:<code>` or a PROJ string.
    pub(crate) fn parse(s: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let s = s.trim();
        if let Some((authority, code)) = s.split_once(':')
            && authority.eq_ignore_ascii_case("EPSG")
            && let Ok(code) = code.parse()
        {
            return Self::from_epsg(code);
        }
        if s.starts_with('+') {
            return Self::from_proj_string(s);
        }
        Err(format!(
            "unsupported CRS `{s}`: expected an EPSG code (e.g. EPSG:4326) or a PROJ string (e.g. \"+proj=utm +zone=54 +datum=WGS84\")"
        )
        .into())
    }

    /// Look up an EPSG code. Fails if the datum shift to WGS 84 is unknown.
    pub(crate) fn from_epsg(code: i32) -> Result<Self, Box<dyn std::error::Error>> {
        let name = format!("EPSG:{code}");
        let definition = epsg_utils::epsg_to_wkt2(code)
            .and_then(epsg_utils::parse_wkt2)
            .map_err(|e| format!("{name}: {e}"))?;
        let datum = horizontal_datum(&definition)
            .ok_or_else(|| format!("{name} is not a projected or geographic CRS"))?;
        if !is_in_degrees_if_geographic(&definition) {
            return Err(format!(
                "{name} is not supported because its coordinates are not in degrees"
            )
            .into());
        }
        let mut proj_string = definition
            .to_proj_string()
            .map_err(|e| format!("{name}: {e}"))?;

        // The PROJ string has no datum shift (except what `+datum` implies), and
        // proj4rs would silently treat that as "no shift needed".
        let mut approximate_shift = None;
        if is_wgs84_equivalent(datum) {
            if !has_datum_shift(&proj_string) {
                proj_string.push_str(" +towgs84=0,0,0");
            }
        } else if let Some(shift) = known_datum_shift(datum) {
            proj_string.push_str(&format!(" +towgs84={}", shift.towgs84));
            approximate_shift = Some(ApproximateShift {
                datum_name: datum_name(datum).to_string(),
                shift,
            });
        } else {
            let proj_string = proj_string.trim_end_matches(" +type=crs");
            let suggestion = if is_on_sphere(proj_string)? {
                null_grid_suggestion(proj_string)
            } else {
                format!(
                    "Specify it with a PROJ string, e.g. --src-crs \"{proj_string} +towgs84=<dx>,<dy>,<dz>\""
                )
            };
            return Err(format!(
                "{name}: the shift from its datum ({}) to WGS 84 is unknown. {suggestion}",
                datum_name(datum)
            )
            .into());
        }

        Ok(Self {
            approximate_shift,
            ..Self::new(name, &proj_string)?
        })
    }

    fn from_proj_string(s: &str) -> Result<Self, Box<dyn std::error::Error>> {
        if !has_datum_shift(s) {
            let suggestion = if is_on_sphere(s)? {
                null_grid_suggestion(s)
            } else {
                "Add +datum, +towgs84, or +nadgrids (+towgs84=0,0,0 if the datum is equivalent to WGS 84)".to_string()
            };
            return Err(
                format!("the datum shift to WGS 84 is unknown for `{s}`. {suggestion}").into(),
            );
        }
        Self::new(s.to_string(), s)
    }

    fn new(name: String, proj_string: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let parse = |s: &str| {
            Proj::from_proj_string(s).map_err(|e| format!("CRS `{name}` is not supported: {e}"))
        };
        let mut proj = parse(proj_string)?;
        // proj4rs uses a sphere of the semi-major axis for these, but PROJ does not
        let workaround = match proj.projname() {
            // PROJ older than 9.8 used the same sphere, and a file does not say which
            // version made it. +nadgrids=@null discards the datum shift, if any.
            "eqc" => Some(format!(
                "If the datum is equivalent to WGS 84 and the file was made with PROJ older than 9.8 (e.g. by GDAL), use --src-crs \"{} +R={} +nadgrids=@null\". Otherwise, reproject it to another CRS first, e.g. with `gdal raster reproject -d EPSG:3857` (requires PROJ 9.8 or later, unless the file was made with an older one)",
                proj_string.trim_end_matches(" +type=crs"),
                proj.ellipse_parameters().0,
            )),
            "mill" => {
                Some("If the datum is equivalent to WGS 84, add `+R_A +nadgrids=@null`".to_string())
            }
            _ => None,
        };
        if let Some(workaround) = workaround
            && !is_on_sphere(proj_string)?
        {
            return Err(format!(
                "CRS `{name}` is not supported: +proj={} can be converted only on a sphere, not on an ellipsoid. {workaround}",
                proj.projname()
            )
            .into());
        }
        let null_grid = proj_string
            .split_whitespace()
            .any(|param| param == "+nadgrids=@null");
        let wgs84: &'static Proj = if null_grid { &WGS84_NULL_GRID } else { &WGS84 };
        let mut wraps_longitudes = !proj.is_latlong();
        // The edges of these projections are ±180°. Do not wrap coordinates beyond them.
        if matches!(proj.projname(), "merc" | "webmerc" | "eqc" | "cea" | "mill")
            && proj.longitude_of_origin() == 0.0
            && proj.from_greenwich() == 0.0
        {
            proj = parse(&format!("{proj_string} +over"))?;
            // A datum shift wraps longitudes in spite of +over
            let (x, _) = transform(wgs84, &proj, 1.5 * PI, 0.0)?;
            wraps_longitudes = x < 0.0;
        }
        Ok(Self {
            name,
            proj,
            wgs84,
            wraps_longitudes,
            approximate_shift: None,
        })
    }

    /// The EPSG code or PROJ string this was created from.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// Whether longitudes that differ by 360° have the same coordinates.
    ///
    /// This is the case for most projected CRSs, and [`Self::to_web_mercator`] returns
    /// longitudes within ±180° for them. Otherwise, longitudes beyond ±180° have
    /// coordinates of their own, e.g. 190° in EPSG:4326.
    pub(crate) fn wraps_longitudes(&self) -> bool {
        self.wraps_longitudes
    }

    /// A message to show to the user if an approximate datum shift is used.
    pub(crate) fn approximate_shift_note(&self) -> Option<String> {
        let ApproximateShift { datum_name, shift } = self.approximate_shift.as_ref()?;
        Some(format!(
            "using an approximate datum shift from {datum_name} to WGS 84 (+towgs84={}, accuracy: about {} m). Use --src-crs with a PROJ string to specify another one",
            shift.towgs84, shift.accuracy
        ))
    }

    /// The result can be slightly outside of the world: the edges of a raster can exceed
    /// ±180° or ±90° by half a pixel or by a rounding error, and must not flip to the
    /// opposite side.
    pub(crate) fn to_web_mercator(
        &self,
        x: f64,
        y: f64,
    ) -> Result<(f64, f64), Box<dyn std::error::Error>> {
        let clamp_latitude = |lat: f64| lat.clamp(-FRAC_PI_2, FRAC_PI_2);
        let (lon, lat) = if self.proj.is_latlong() {
            // Half a pixel is a few degrees at most
            if y.abs() > 100.0 {
                return Err(format!(
                    "latitude {y} is out of range. The coordinates are probably not in degrees, i.e. {} is not the right CRS",
                    self.name
                )
                .into());
            }
            let x = x.to_radians();
            // A datum shift fails beyond the poles
            let y = clamp_latitude(y.to_radians());
            let (lon, lat) = transform(&self.proj, self.wgs84, x, y)?;
            (nearest_longitude(lon, x), lat)
        } else {
            let (lon, lat) = transform(&self.proj, self.wgs84, x, y)?;
            if self.proj.from_greenwich() == 0.0 {
                (lon, lat)
            } else {
                // proj4rs wraps longitudes before it adds the prime meridian
                (nearest_longitude(lon, 0.0), lat)
            }
        };
        let lat = clamp_latitude(lat);
        finite(EARTH_RADIUS * lon, EARTH_RADIUS * lat.tan().asinh())
    }

    pub(crate) fn web_mercator_to_crs(
        &self,
        x: f64,
        y: f64,
    ) -> Result<(f64, f64), Box<dyn std::error::Error>> {
        let (lon, lat) = web_mercator_to_lonlat_radians(x, y);
        let (x, y) = transform(self.wgs84, &self.proj, lon, lat)?;
        if self.proj.is_latlong() {
            // Otherwise, the tile would be torn apart at the antimeridian.
            let x = nearest_longitude(x, lon);
            finite(x.to_degrees(), y.to_degrees())
        } else {
            finite(x, y)
        }
    }
}

/// Web Mercator → WGS 84 longitude/latitude in degrees.
pub(crate) fn web_mercator_to_lonlat(x: f64, y: f64) -> (f64, f64) {
    let (lon, lat) = web_mercator_to_lonlat_radians(x, y);
    (lon.to_degrees(), lat.to_degrees())
}

// Web Mercator is computed here rather than by proj4rs, which wraps longitudes at
// ±180° (the edge of the outermost tiles) and rejects the poles.
fn web_mercator_to_lonlat_radians(x: f64, y: f64) -> (f64, f64) {
    (x / EARTH_RADIUS, (y / EARTH_RADIUS).sinh().atan())
}

/// The equivalent of `lon` nearest to `reference`. Angles are in radians.
///
/// With the longitude before a datum shift as `reference`, it undoes the flip between
/// 180° and -180° that the shift can cause.
fn nearest_longitude(lon: f64, reference: f64) -> f64 {
    lon + TAU * ((reference - lon) / TAU).round()
}

/// Transform a point between CRSs. Angles are in radians.
fn transform(
    src: &Proj,
    dst: &Proj,
    x: f64,
    y: f64,
) -> Result<(f64, f64), Box<dyn std::error::Error>> {
    let mut point = (x, y, 0.0);
    proj4rs::transform::transform(src, dst, &mut point)?;
    Ok((point.0, point.1))
}

fn finite(x: f64, y: f64) -> Result<(f64, f64), Box<dyn std::error::Error>> {
    if x.is_finite() && y.is_finite() {
        Ok((x, y))
    } else {
        Err("coordinate is outside of the projection domain".into())
    }
}

fn horizontal_datum(crs: &CrsDefinition) -> Option<&Datum> {
    match crs {
        CrsDefinition::ProjectedCrs(crs) => Some(&crs.base_geodetic_crs.datum),
        CrsDefinition::GeogCrs(crs) => Some(&crs.datum),
        CrsDefinition::CompoundCrs(crs) => crs.components.iter().find_map(|c| match c {
            SingleCrs::ProjectedCrs(crs) => Some(&crs.base_geodetic_crs.datum),
            SingleCrs::GeogCrs(crs) => Some(&crs.datum),
            _ => None,
        }),
        CrsDefinition::GeodCrs(_) | CrsDefinition::VertCrs(_) => None,
    }
}

/// `+proj=longlat` implies degrees, but some CRSs (e.g. EPSG:4807) use grads.
fn is_in_degrees_if_geographic(crs: &CrsDefinition) -> bool {
    let cs = match crs {
        CrsDefinition::GeogCrs(crs) => &crs.coordinate_system,
        CrsDefinition::CompoundCrs(crs) => {
            match crs.components.iter().find_map(|c| match c {
                SingleCrs::GeogCrs(crs) => Some(&crs.coordinate_system),
                _ => None,
            }) {
                Some(cs) => cs,
                None => return true,
            }
        }
        _ => return true,
    };
    // The third axis, if any, is the height
    cs.axes
        .iter()
        .take(2)
        .filter_map(|axis| axis.unit.as_ref().or(cs.cs_unit.as_ref()))
        .all(|unit| {
            unit.conversion_factor
                .is_some_and(|factor| (factor - 1f64.to_radians()).abs() < 1e-9)
        })
}

fn is_wgs84_equivalent(datum: &Datum) -> bool {
    datum_epsg(datum).is_some_and(|code| WGS84_EQUIVALENT_DATUMS.binary_search(&code).is_ok())
}

fn known_datum_shift(datum: &Datum) -> Option<&'static DatumShift> {
    let code = datum_epsg(datum)?;
    DATUM_SHIFTS.iter().find(|shift| shift.datum == code)
}

fn datum_epsg(datum: &Datum) -> Option<i64> {
    let identifiers = match datum {
        Datum::ReferenceFrame(frame) => &frame.identifiers,
        Datum::Ensemble(ensemble) => &ensemble.identifiers,
    };
    identifiers
        .iter()
        .find_map(|id| match id.authority_unique_id {
            AuthorityId::Number(n) if id.authority_name == "EPSG" => Some(n as i64),
            _ => None,
        })
}

fn datum_name(datum: &Datum) -> &str {
    match datum {
        Datum::ReferenceFrame(frame) => &frame.name,
        Datum::Ensemble(ensemble) => &ensemble.name,
    }
}

/// Whether the ellipsoid of a PROJ string is a sphere.
///
/// This cannot be asked of the `Proj` itself, because proj4rs replaces the ellipsoid
/// with a sphere for the projections that it implements only on a sphere.
fn is_on_sphere(proj_string: &str) -> Result<bool, Box<dyn std::error::Error>> {
    // The first one wins if a parameter is repeated. The null grid is for datums whose
    // grids are not available (e.g. NAD27), which do not matter here.
    let longlat = Proj::from_proj_string(&format!("+proj=longlat +nadgrids=@null {proj_string}"))
        .map_err(|e| format!("CRS `{proj_string}` is not supported: {e}"))?;
    let (major, minor) = longlat.ellipse_parameters();
    Ok(major == minor)
}

/// What to do if the datum shift of a CRS on a sphere is unknown.
///
/// `+towgs84=0,0,0` would convert the latitudes to the WGS 84 ellipsoid (by up to about
/// 21 km), but they are usually meant to be used as they are.
fn null_grid_suggestion(proj_string: &str) -> String {
    format!(
        "To use the latitudes on the sphere as they are, specify --src-crs \"{proj_string} +nadgrids=@null\""
    )
}

/// Whether a PROJ string says how its datum relates to WGS 84.
fn has_datum_shift(proj_string: &str) -> bool {
    proj_string.split_whitespace().any(|param| {
        ["+datum=", "+towgs84=", "+nadgrids="]
            .iter()
            .any(|key| param.starts_with(key))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resample::types::ORIGIN_SHIFT as EDGE;

    /// Expected values are from PROJ 9.8.1.
    #[test]
    fn matches_proj() {
        let cases = [
            ("EPSG:4326", 139.7, 35.7, 15551332.863820, 4259419.965548),
            ("EPSG:3857", 15551332.0, 4259419.0, 15551332.0, 4259419.0),
            // UTM
            (
                "EPSG:32654",
                386000.0,
                3950000.0,
                15555798.378554,
                4257682.167164,
            ),
            // Northing/easting axis order
            (
                "EPSG:6677",
                -12000.0,
                -35000.0,
                15551416.901557,
                4257289.327133,
            ),
            // US survey foot
            (
                "EPSG:2230",
                6280000.0,
                1860000.0,
                -13042889.595126,
                3864385.702032,
            ),
            (
                "EPSG:3035",
                4321000.0,
                3210000.0,
                1113194.907933,
                6800125.454397,
            ),
            (
                "EPSG:2193",
                1750000.0,
                5920000.0,
                19445574.400695,
                -4418778.858844,
            ),
            // Built-in datum shifts: Tokyo, OSGB36, CH1903+, Amersfoort, NTF (Paris)
            (
                "EPSG:30169",
                -12000.0,
                -35000.0,
                15551055.752976,
                4257728.344926,
            ),
            (
                "EPSG:27700",
                530000.0,
                180000.0,
                -14288.295295,
                6710932.763392,
            ),
            (
                "EPSG:2056",
                2600000.0,
                1200000.0,
                828064.773290,
                5934093.187678,
            ),
            (
                "EPSG:28992",
                155000.0,
                463000.0,
                599700.751356,
                6828231.372688,
            ),
            (
                "EPSG:27572",
                600000.0,
                2428000.0,
                260098.620600,
                6249506.386146,
            ),
            // Equidistant Cylindrical on a sphere
            (
                "+proj=eqc +R=6378137 +nadgrids=@null",
                1000000.0,
                6679000.0,
                1000000.0,
                8399399.002422,
            ),
            // Miller Cylindrical on the authalic sphere (ESRI:54003)
            (
                "+proj=mill +R_A +datum=WGS84",
                1000000.0,
                6079000.0,
                1001119.103890,
                6450298.652156,
            ),
            // The workaround in the error message has to work with +towgs84, too
            (
                "+proj=mill +ellps=WGS84 +towgs84=0,0,0 +R_A +nadgrids=@null",
                1000000.0,
                6079000.0,
                1001119.103890,
                6450298.652156,
            ),
            // Datum shift given by the user (Tokyo)
            (
                "+proj=longlat +ellps=bessel +towgs84=-146.414,507.337,680.507",
                139.7,
                35.7,
                15550973.408663,
                4259863.420348,
            ),
        ];
        for (def, x, y, merc_x, merc_y) in cases {
            let crs = Crs::parse(def).unwrap();
            let (mx, my) = crs.to_web_mercator(x, y).unwrap();
            assert!(
                (mx - merc_x).hypot(my - merc_y) < 1e-3,
                "{def}: got ({mx}, {my})"
            );
            let (bx, by) = crs.web_mercator_to_crs(mx, my).unwrap();
            // Not exact because a datum shift changes the height, which is discarded
            assert!((bx - x).hypot(by - y) < 1e-2, "{def}: got ({bx}, {by})");
        }
    }

    /// Bonaire has almost the same coordinates as WGS 84, but on a different
    /// ellipsoid. Expected values are from PROJ 9.8.1.
    #[test]
    fn bonaire_matches_proj() {
        let cases = [
            ("EPSG:10758", -68.3, 12.16, -7603121.258413, 1363922.595709),
            (
                "EPSG:10759",
                17964.0,
                19139.0,
                -7603120.855649,
                1363922.505485,
            ),
        ];
        for (def, x, y, merc_x, merc_y) in cases {
            let crs = Crs::parse(def).unwrap();
            let (mx, my) = crs.to_web_mercator(x, y).unwrap();
            // Not exact because +towgs84 approximates the rotation, which is large
            assert!(
                (mx - merc_x).hypot(my - merc_y) < 0.1,
                "{def}: got ({mx}, {my})"
            );
        }
    }

    #[test]
    fn antimeridian_and_poles_do_not_wrap_or_fail() {
        for def in [
            "EPSG:4326",
            "EPSG:6668",
            "+proj=longlat +ellps=intl +towgs84=59.47,-5.04,187.44",
        ] {
            let crs = Crs::parse(def).unwrap();
            for (x, lon) in [(EDGE, 180.0), (-EDGE, -180.0)] {
                let (got, _) = crs.web_mercator_to_crs(x, -2_000_000.0).unwrap();
                assert!((got - lon).abs() < 0.01, "{def}: {x} -> {got}");
            }
        }
        let web_mercator = Crs::parse("EPSG:3857").unwrap();
        for x in [EDGE, -EDGE] {
            let (got, _) = web_mercator.web_mercator_to_crs(x, EDGE).unwrap();
            assert!((got - x).abs() < 1e-6, "{x} -> {got}");
        }
        let wgs84 = Crs::parse("EPSG:4326").unwrap();
        let (x, y) = wgs84.to_web_mercator(180.0, 90.0).unwrap();
        assert!((x - EDGE).abs() < 1e-6 && y > EDGE);
        let (x, _) = wgs84.to_web_mercator(-180.0, -90.0).unwrap();
        assert!((x + EDGE).abs() < 1e-6);
    }

    #[test]
    fn raster_edges_slightly_outside_of_the_world_do_not_flip() {
        // (CRS, x of 180°, y beyond the pole if the projection has one)
        for (def, x_180, y) in [
            ("EPSG:3857", EDGE, None),
            (
                "+proj=merc +a=6378137 +b=6378137 +nadgrids=@null",
                EDGE,
                None,
            ),
            ("EPSG:3395", EDGE, None),
            (
                "+proj=eqc +R=6378137 +nadgrids=@null",
                EDGE,
                Some(EDGE / 2.0 + 50_000.0),
            ),
            ("EPSG:6933", 17_367_530.445, None),
            (
                "+proj=mill +R_A +datum=WGS84",
                20_015_109.356,
                Some(14_691_480.8 + 50_000.0),
            ),
        ] {
            let crs = Crs::parse(def).unwrap();
            for sign in [1.0, -1.0] {
                // Rounding error, and half a pixel
                for overshoot in [0.02, 50_000.0] {
                    let (x, _) = crs
                        .to_web_mercator(sign * (x_180 + overshoot), 0.0)
                        .unwrap();
                    assert!(x * sign > EDGE, "{def}: {x}");
                }
                if let Some(y) = y {
                    let (_, y) = crs.to_web_mercator(0.0, sign * y).unwrap();
                    assert!(y * sign > EDGE, "{def}: {y}");
                }
            }
        }
        for def in [
            "EPSG:4326",
            "+proj=longlat +ellps=intl +towgs84=59.47,-5.04,187.44",
        ] {
            let crs = Crs::parse(def).unwrap();
            for sign in [1.0, -1.0] {
                for overshoot in [1e-6, 0.25] {
                    let lon = sign * (180.0 + overshoot);
                    let (x, _) = crs.to_web_mercator(lon, 0.0).unwrap();
                    let got = web_mercator_to_lonlat(x, 0.0).0;
                    assert!((got - lon).abs() < 0.01, "{def}: {lon} -> {got}");

                    let lat = sign * (90.0 + overshoot);
                    let (_, y) = crs.to_web_mercator(10.0, lat).unwrap();
                    assert!(y * sign > EDGE, "{def}: {lat} -> {y}");
                }
            }
        }
    }

    #[test]
    fn longitude_is_normalized_with_prime_meridian() {
        // Ferro is 17°40' west of Greenwich, so the central meridian is -181°
        let crs = Crs::parse("+proj=tmerc +lon_0=-163.3333333 +pm=ferro +datum=WGS84").unwrap();
        let (x, y) = crs.to_web_mercator(0.0, 0.0).unwrap();
        let (lon, _) = web_mercator_to_lonlat(x, y);
        assert!((lon - 179.0).abs() < 1e-6, "{lon}");
    }

    #[test]
    fn longitudes_wrap_except_in_degrees_and_with_edges_at_the_antimeridian() {
        for (def, wraps) in [
            ("EPSG:4326", false),
            ("EPSG:4301", false),
            ("EPSG:3857", false),
            ("EPSG:3395", false),
            ("EPSG:6933", false),
            ("EPSG:3832", true),
            ("EPSG:32601", true),
            ("EPSG:3031", true),
            // A datum shift wraps longitudes
            ("+proj=merc +ellps=bessel +towgs84=-146,507,680", true),
        ] {
            let crs = Crs::parse(def).unwrap();
            assert_eq!(crs.wraps_longitudes(), wraps, "{def}");
            let x = |lon: f64| {
                let x = lon / 180.0 * EDGE;
                crs.web_mercator_to_crs(x, EDGE / 2.0).unwrap().0
            };
            assert_eq!((x(-170.0) - x(190.0)).abs() < 1e-3, wraps, "{def}");
        }
    }

    #[test]
    fn rejects_metres_in_geographic_crs() {
        // With and without a datum shift
        for def in ["EPSG:4301", "EPSG:4326"] {
            let crs = Crs::parse(def).unwrap();
            let e = crs.to_web_mercator(-12000.0, -35000.0).unwrap_err();
            assert!(e.to_string().contains("not in degrees"), "{e}");
        }
    }

    fn parse_error(def: &str) -> String {
        match Crs::parse(def) {
            Ok(_) => panic!("{def} should be rejected"),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn rejects_unknown_datum_shift() {
        for def in [
            // NAD27, NAD27 (projected), ED50
            "EPSG:4267",
            "EPSG:26710",
            "EPSG:4230",
            "+proj=utm +zone=54 +ellps=GRS80",
            // The ellipsoid defaults to WGS 84
            "+proj=longlat",
        ] {
            let e = parse_error(def);
            assert!(
                e.contains("is unknown") && e.contains("+towgs84=") && !e.contains("@null"),
                "{def}: {e}"
            );
        }
        let e = parse_error("+proj=longlat +ellps=unknown");
        assert!(e.contains("is not supported"), "{e}");
    }

    #[test]
    fn unknown_datum_shift_error_suggests_null_grid_for_sphere() {
        let modis_y = 6371007.181 * 45f64.to_radians();
        // All of the points are at 45°N
        for (def, x, y, expected_lon) in [
            ("+proj=longlat +R=6371007.181", 10.0, 45.0, 10.0),
            ("+proj=longlat +a=6371000 +b=6371000", 10.0, 45.0, 10.0),
            ("+proj=longlat +ellps=sphere", 10.0, 45.0, 10.0),
            ("+proj=sinu +R=6371007.181", 0.0, modis_y, 0.0),
            ("EPSG:10346", 10.0, 45.0, 10.0),
        ] {
            let e = parse_error(def);
            assert!(!e.contains("+towgs84"), "{def}: {e}");
            let suggested = e.split('"').nth(1).unwrap();
            let crs = Crs::parse(suggested).unwrap();
            let (x, y) = crs.to_web_mercator(x, y).unwrap();
            let (lon, lat) = web_mercator_to_lonlat(x, y);
            assert!(
                (lon - expected_lon).abs() < 1e-9 && (lat - 45.0).abs() < 1e-9,
                "{suggested}: got ({lon}, {lat})"
            );
        }
    }

    #[test]
    fn notes_only_approximate_shifts() {
        let note = |def| Crs::parse(def).unwrap().approximate_shift_note();
        assert!(note("EPSG:30169").unwrap().contains("Tokyo"));
        assert!(note("EPSG:10758").unwrap().contains("Bonaire"));
        assert!(note("EPSG:6677").is_none());
        assert!(note("+proj=longlat +ellps=bessel +towgs84=-146,507,680").is_none());
    }

    #[test]
    fn rejects_unsupported_definitions() {
        for def in ["WGS 84", "4326", "EPSG:abc", "PROJCS[\"x\"]"] {
            assert!(parse_error(def).contains("unsupported CRS"), "{def}");
        }
        // Unknown code, vertical CRS, geocentric CRS, coordinates in grads
        for def in ["EPSG:1", "EPSG:5773", "EPSG:4978", "EPSG:4807"] {
            parse_error(def);
        }
    }

    #[test]
    fn rejects_sphere_only_projections_on_ellipsoid() {
        for def in [
            "EPSG:4087",
            // The ellipsoid defaults to WGS 84
            "+proj=eqc +nadgrids=@null",
            "+proj=mill +datum=WGS84",
        ] {
            let e = parse_error(def);
            assert!(e.contains("only on a sphere"), "{def}: {e}");
        }
    }

    /// Expected values are from PROJ 9.5.1, which used a sphere.
    #[test]
    fn equidistant_cylindrical_error_suggests_crs_for_old_proj() {
        for (def, merc_x) in [
            ("EPSG:4087", 1000000.0),
            (
                "+proj=eqc +lat_ts=30 +lon_0=10 +datum=WGS84",
                2267895.446312,
            ),
        ] {
            let e = parse_error(def);
            let suggested = e.split('"').nth(1).unwrap();
            let crs = Crs::parse(suggested).unwrap();
            let (x, y) = crs.to_web_mercator(1000000.0, 6079000.0).unwrap();
            assert!(
                (x - merc_x).hypot(y - 7286268.256133) < 1e-3,
                "{suggested}: got ({x}, {y})"
            );
        }
        // The suggested CRS has no datum shift
        let e = parse_error("+proj=eqc +ellps=bessel +towgs84=-146.414,507.337,680.507");
        assert!(e.contains("If the datum is equivalent to WGS 84"), "{e}");
    }

    #[test]
    fn datum_tables_are_consistent() {
        assert!(WGS84_EQUIVALENT_DATUMS.is_sorted());
        assert!(DATUM_SHIFTS.is_sorted_by_key(|shift| shift.datum));
        for shift in DATUM_SHIFTS {
            assert!(!WGS84_EQUIVALENT_DATUMS.contains(&shift.datum));
        }
    }
}
