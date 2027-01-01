use super::{NoDataSpec, NoDataValue};

/// Parse one value (gray) or three comma-separated ones (RGB), e.g. `"-9999"`, `"255.0"`, `"nan"`
/// or `"255,255,255"`. Whether an input file can have the value depends on its sample type.
pub(crate) fn parse_nodata(
    value: Option<&str>,
) -> Result<Option<NoDataSpec>, Box<dyn std::error::Error>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }

    let parts = value
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::parse)
        .collect::<Result<Vec<NoDataValue>, _>>()
        .map_err(|_| format!("invalid --nodata value: {value}"))?;
    match parts[..] {
        [v] => Ok(Some(NoDataSpec([v; 3]))),
        [r, g, b] => Ok(Some(NoDataSpec([r, g, b]))),
        _ => Err(format!("invalid --nodata value: {value}. Use '0' or '255,255,255'.").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(value: &str) -> Option<[f64; 3]> {
        parse_nodata(Some(value))
            .unwrap()
            .map(|spec| spec.0.map(|v| v.float))
    }

    #[test]
    fn parses_empty_as_none() {
        assert!(parse_nodata(None).unwrap().is_none());
        assert!(parse("").is_none());
        assert!(parse("   ").is_none());
    }

    #[test]
    fn parses_gray_value() {
        assert_eq!(parse("42"), Some([42.0; 3]));
        assert_eq!(parse("-9999"), Some([-9999.0; 3]));
        assert!(parse("nan").unwrap()[0].is_nan());
    }

    #[test]
    fn parses_rgb_value_with_spaces() {
        assert_eq!(parse(" 1, 2 ,3 "), Some([1.0, 2.0, 3.0]));
    }

    #[test]
    fn parses_float_style_values() {
        assert_eq!(parse("0.0"), Some([0.0; 3]));
        assert_eq!(parse("255.0"), Some([255.0; 3]));
        assert_eq!(parse("1.0, 2.0, 3.0"), Some([1.0, 2.0, 3.0]));
    }

    #[test]
    fn keeps_integers_exact() {
        for (value, expected) in [
            ("-9007199254740993", Some(-9007199254740993)),
            ("18446744073709551615", Some(u64::MAX.into())),
            ("255.0", Some(255)),
            ("1e3", Some(1000)),
            ("0.5", None),
            ("nan", None),
            ("-inf", None),
        ] {
            let spec = parse_nodata(Some(value)).unwrap().unwrap();
            assert_eq!(spec.0[0].integer, expected, "{value}");
        }
    }

    #[test]
    fn rejects_invalid_values() {
        assert!(parse_nodata(Some("1,2")).is_err());
        assert!(parse_nodata(Some("x")).is_err());
        assert!(parse_nodata(Some("1,2,x")).is_err());
    }
}
