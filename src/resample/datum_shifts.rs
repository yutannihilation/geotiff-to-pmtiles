//! Datum shifts of well-known datums that are not equivalent to WGS 84.
//!
//! Only datums for which one set of parameters fits the whole area are listed. For
//! example, NAD27 and ED50 are not, because their shifts vary by region.

pub(super) struct DatumShift {
    /// EPSG code of the geodetic datum.
    pub(super) datum: i64,
    /// Value for `+towgs84=`.
    pub(super) towgs84: &'static str,
    /// Accuracy stated by EPSG, in metres.
    pub(super) accuracy: f64,
}

/// In ascending order of the datum code. The comments show the EPSG code of the
/// coordinate transformation where the parameters are from.
pub(super) const DATUM_SHIFTS: &[DatumShift] = &[
    // China 2000 (none in EPSG; aligned to ITRF97 at epoch 2000.0)
    DatumShift {
        datum: 1043,
        towgs84: "0,0,0",
        accuracy: 1.0,
    },
    // Bonaire (EPSG:10769; the signs of the rotations are flipped because it is a
    // coordinate frame rotation)
    DatumShift {
        datum: 1396,
        towgs84: "-366.1939,-115.0688,-776.7039,-20.96308,-16.462749,14.276379,-12.809",
        accuracy: 1.0,
    },
    // Greek Geodetic Reference System 1987 (EPSG:1272)
    DatumShift {
        datum: 6121,
        towgs84: "-199.87,74.79,246.62",
        accuracy: 1.0,
    },
    // Kartastokoordinaattijarjestelma (1966) (EPSG:10099)
    DatumShift {
        datum: 6123,
        towgs84: "-96.062,-82.428,-121.753,4.801,0.345,-1.376,1.496",
        accuracy: 1.0,
    },
    // Israel 1993 (EPSG:9676)
    DatumShift {
        datum: 6141,
        towgs84: "23.772,17.49,17.859,-0.3132,-1.85274,1.67299,-5.4262",
        accuracy: 0.5,
    },
    // CH1903 (EPSG:1766)
    DatumShift {
        datum: 6149,
        towgs84: "674.374,15.056,405.346",
        accuracy: 1.5,
    },
    // CH1903+ (EPSG:1676)
    DatumShift {
        datum: 6150,
        towgs84: "674.374,15.056,405.346",
        accuracy: 1.0,
    },
    // Lisbon 1937 (EPSG:1988)
    DatumShift {
        datum: 6207,
        towgs84: "-288.885,-91.744,126.244,-1.691,0.41,-0.211,-4.598",
        accuracy: 2.0,
    },
    // New Zealand Geodetic Datum 1949 (EPSG:1564)
    DatumShift {
        datum: 6272,
        towgs84: "59.47,-5.04,187.44,0.47,-0.1,1.024,-4.5993",
        accuracy: 4.0,
    },
    // Nouvelle Triangulation Francaise (EPSG:1193)
    DatumShift {
        datum: 6275,
        towgs84: "-168,-60,320",
        accuracy: 2.0,
    },
    // Ordnance Survey of Great Britain 1936 (EPSG:1314)
    DatumShift {
        datum: 6277,
        towgs84: "446.448,-125.157,542.06,0.15,0.247,0.842,-20.489",
        accuracy: 2.0,
    },
    // Amersfoort (EPSG:4833)
    DatumShift {
        datum: 6289,
        towgs84: "565.4171,50.3319,465.5524,-0.3989574,0.3439878,-1.8774016,4.0725",
        accuracy: 1.0,
    },
    // TM65 (EPSG:1641)
    DatumShift {
        datum: 6299,
        towgs84: "482.5,-130.6,564.6,-1.042,-0.214,-0.631,8.15",
        accuracy: 1.0,
    },
    // Geodetic Datum of 1965 (EPSG:1954)
    DatumShift {
        datum: 6300,
        towgs84: "482.5,-130.6,564.6,-1.042,-0.214,-0.631,8.15",
        accuracy: 1.0,
    },
    // Tokyo (EPSG:15484)
    DatumShift {
        datum: 6301,
        towgs84: "-146.414,507.337,680.507",
        accuracy: 9.0,
    },
    // Militar-Geographische Institut (EPSG:1618)
    DatumShift {
        datum: 6312,
        towgs84: "577.326,90.129,463.919,5.137,1.474,5.297,2.4232",
        accuracy: 1.5,
    },
    // Reseau National Belge 1972 (EPSG:15929)
    DatumShift {
        datum: 6313,
        towgs84: "-106.8686,52.2978,-103.7239,0.3366,-0.457,1.8422,-1.2747",
        accuracy: 1.0,
    },
    // Deutsches Hauptdreiecksnetz (EPSG:1777)
    DatumShift {
        datum: 6314,
        towgs84: "598.1,73.7,418.2,0.202,0.045,-2.455,6.7",
        accuracy: 3.0,
    },
    // Hong Kong 1980 (EPSG:1825)
    DatumShift {
        datum: 6611,
        towgs84: "-162.619,-276.959,-161.764,0.067753,-2.243648,-1.158828,-1.094246",
        accuracy: 1.0,
    },
    // Nouvelle Triangulation Francaise (Paris) (EPSG:1193)
    DatumShift {
        datum: 6807,
        towgs84: "-168,-60,320",
        accuracy: 2.0,
    },
];
