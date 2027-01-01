use clap::Parser;
use clap::value_parser;

use crate::convert::ValueRange;

#[derive(Debug, Parser)]
#[command(name = "geotiff-to-pmtiles")]
#[command(about = "Convert GeoTIFF to PMTiles with AVIF, PNG, or WebP image tiles")]
pub struct Cli {
    /// Input GeoTIFF path(s) and/or glob pattern(s) (e.g. data/*.tif data/a.tif).
    #[arg(required = true, num_args = 1..)]
    pub input: Vec<String>,
    /// Output PMTiles path.
    #[arg(short, long, default_value = "out.pmtiles")]
    pub output: std::path::PathBuf,
    /// Source CRS as an EPSG code (e.g. "EPSG:4326") or a PROJ string. Overrides the CRS of the input files.
    #[arg(long)]
    pub src_crs: Option<String>,
    /// NoData value in the input files, e.g. "0", "-9999" or "255,255,255". If omitted, it is the GDAL_NODATA tag of each file.
    #[arg(long, allow_hyphen_values = true)]
    pub nodata: Option<String>,
    /// Values to map to 0 and 255 in the tiles, e.g. "0,4000". If omitted, it is the minimum and maximum of all input files. Ignored for 8-bit files, which are not scaled.
    #[arg(long, value_name = "MIN,MAX", allow_hyphen_values = true)]
    pub range: Option<ValueRange>,
    /// Minimum zoom level. If omitted, it is auto-determined.
    #[arg(long)]
    pub min_zoom: Option<u8>,
    /// Maximum zoom level. If omitted, defaults to min_zoom + 3.
    #[arg(long)]
    pub max_zoom: Option<u8>,
    /// Resampling method.
    #[arg(long, value_enum, default_value_t = Resampling::Average)]
    pub resampling: Resampling,
    /// Tile image format.
    #[arg(long = "tile-format", value_enum, default_value_t = TileFormat::Avif)]
    pub tile_format: TileFormat,
    /// AVIF quality in the range 1..=100 (higher is better quality, larger files). Ignored for other formats.
    #[arg(
        long = "quality",
        default_value_t = crate::resample::DEFAULT_AVIF_QUALITY,
        value_parser = value_parser!(u8).range(1..=100)
    )]
    pub avif_quality: u8,
    /// AVIF speed in the range 1..=10 (lower is slower but better compression). Ignored for other formats.
    #[arg(
        long = "speed",
        default_value_t = crate::resample::DEFAULT_AVIF_SPEED,
        value_parser = value_parser!(u8).range(1..=10)
    )]
    pub avif_speed: u8,
    /// PNG compression preset. Ignored for other formats.
    #[arg(long = "png-compression", value_enum, default_value_t = PngCompression::Balanced)]
    pub png_compression: PngCompression,
    /// WebP quality for lossy mode in the range 1..=100 (higher is better quality, larger files). Ignored for other formats.
    #[arg(
        long = "webp-quality",
        default_value_t = crate::resample::DEFAULT_WEBP_QUALITY,
        value_parser = value_parser!(u8).range(1..=100)
    )]
    pub webp_quality: u8,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum TileFormat {
    Avif,
    Png,
    WebpLossless,
    WebpLossy,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum PngCompression {
    Fast,
    Balanced,
    High,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum Resampling {
    Nearest,
    Bilinear,
    // Area-weighted mean of all source pixels covered by each output pixel (anti-aliased downsampling).
    Average,
}
