//! Source CRS: resolves EPSG codes and PROJ strings, and transforms coordinates
//! to and from Web Mercator.

use std::f64::consts::{PI, TAU};
use std::sync::LazyLock;

use epsg_utils::crs::{AuthorityId, Crs as CrsDefinition, Datum, SingleCrs};
use proj4rs::Proj;

use super::wgs84_datums::WGS84_EQUIVALENT_DATUMS;

/// Radius of the Web Mercator sphere in metres.
const EARTH_RADIUS: f64 = 6378137.0;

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
        let mut proj_string = definition
            .to_proj_string()
            .map_err(|e| format!("{name}: {e}"))?;

        // The PROJ string has no datum shift (except what `+datum` implies), and
        // proj4rs would silently treat that as "no shift needed".
        if !is_wgs84_equivalent(datum) {
            return Err(format!(
                "{name}: the shift from its datum ({}) to WGS 84 is unknown. Specify it with a PROJ string, e.g. --src-crs \"{} +towgs84=<dx>,<dy>,<dz>\"",
                datum_name(datum),
                proj_string.trim_end_matches(" +type=crs"),
            )
            .into());
        }
        if !has_datum_shift(&proj_string) {
            proj_string.push_str(" +towgs84=0,0,0");
        }

        Self::new(name, &proj_string)
    }

    fn from_proj_string(s: &str) -> Result<Self, Box<dyn std::error::Error>> {
        if !has_datum_shift(s) {
            return Err(format!(
                "the datum shift to WGS 84 is unknown for `{s}`: add +datum, +towgs84, or +nadgrids (+towgs84=0,0,0 if the datum is equivalent to WGS 84)"
            )
            .into());
        }
        Self::new(s.to_string(), s)
    }

    fn new(name: String, proj_string: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let proj = Proj::from_proj_string(proj_string)
            .map_err(|e| format!("CRS `{name}` is not supported: {e}"))?;
        let null_grid = proj_string
            .split_whitespace()
            .any(|param| param == "+nadgrids=@null");
        let wgs84 = if null_grid { &WGS84_NULL_GRID } else { &WGS84 };
        Ok(Self { name, proj, wgs84 })
    }

    /// The EPSG code or PROJ string this was created from.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn to_web_mercator(
        &self,
        x: f64,
        y: f64,
    ) -> Result<(f64, f64), Box<dyn std::error::Error>> {
        let (x, y) = if self.proj.is_latlong() {
            (x.to_radians(), y.to_radians())
        } else {
            (x, y)
        };
        let (mut lon, lat) = transform(&self.proj, self.wgs84, x, y)?;
        // Allow a tiny overshoot so that 180° does not flip to -180°.
        if lon.abs() > PI + 1e-12 {
            lon = (lon + PI).rem_euclid(TAU) - PI;
        }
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
            // A datum shift can flip the sign at the antimeridian, which would tear
            // the tile apart. Stay on the side where the point came from.
            let x = x + TAU * ((lon - x) / TAU).round();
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

fn is_wgs84_equivalent(datum: &Datum) -> bool {
    let identifiers = match datum {
        Datum::ReferenceFrame(frame) => &frame.identifiers,
        Datum::Ensemble(ensemble) => &ensemble.identifiers,
    };
    identifiers.iter().any(|id| match id.authority_unique_id {
        AuthorityId::Number(n) if id.authority_name == "EPSG" => {
            WGS84_EQUIVALENT_DATUMS.binary_search(&(n as i64)).is_ok()
        }
        _ => false,
    })
}

fn datum_name(datum: &Datum) -> &str {
    match datum {
        Datum::ReferenceFrame(frame) => &frame.name,
        Datum::Ensemble(ensemble) => &ensemble.name,
    }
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
            assert!((bx - x).hypot(by - y) < 1e-3, "{def}: got ({bx}, {by})");
        }
    }

    #[test]
    fn antimeridian_and_poles_do_not_wrap_or_fail() {
        const EDGE: f64 = EARTH_RADIUS * PI;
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

    fn parse_error(def: &str) -> String {
        match Crs::parse(def) {
            Ok(_) => panic!("{def} should be rejected"),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn rejects_unknown_datum_shift() {
        // Tokyo, Tokyo (projected), NAD27
        for def in ["EPSG:4301", "EPSG:30169", "EPSG:4267"] {
            let e = parse_error(def);
            assert!(e.contains("is unknown") && e.contains("+towgs84="), "{e}");
        }
        let e = parse_error("+proj=utm +zone=54 +ellps=GRS80");
        assert!(e.contains("is unknown"), "{e}");
    }

    #[test]
    fn rejects_unsupported_definitions() {
        for def in ["WGS 84", "4326", "EPSG:abc", "PROJCS[\"x\"]"] {
            assert!(parse_error(def).contains("unsupported CRS"), "{def}");
        }
        // Unknown code, vertical CRS, geocentric CRS
        for def in ["EPSG:1", "EPSG:5773", "EPSG:4978"] {
            parse_error(def);
        }
    }

    #[test]
    fn datum_table_is_sorted() {
        assert!(WGS84_EQUIVALENT_DATUMS.is_sorted());
    }
}
