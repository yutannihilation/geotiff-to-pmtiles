//! Compare the output with that of GDAL's PMTiles driver (GDAL >= 3.14), which runs in Docker:
//!
//! ```sh
//! cargo test --test gdal -- --ignored
//! ```
//!
//! `tests/gdal/compare.py` makes the input of each case, converts it with GDAL, and compares the
//! tiles. The files are kept in `target/tmp/gdal/<case>`. Set `GDAL_IMAGE` to use another image.
//!
//! The output is not expected to be the same as GDAL's. See `compare.py` for what is checked.

use std::path::Path;
use std::process::Command;

// TODO: use a released version when GDAL 3.14 is out. This is a nightly build.
const DEFAULT_IMAGE: &str = "ghcr.io/osgeo/gdal:ubuntu-small-latest";

/// Run a command, and return its stdout. Panics with all of its output if it fails.
fn run(command: &mut Command) -> String {
    let output = command
        .output()
        .unwrap_or_else(|e| panic!("failed to run {:?}: {e}", command.get_program()));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "{:?} failed:\n{stdout}{stderr}",
        command.get_program()
    );
    stdout.into_owned()
}

/// Run `compare.py` in `dir`.
fn compare_py(dir: &Path, args: &[&str]) -> String {
    let image = std::env::var("GDAL_IMAGE").unwrap_or_else(|_| DEFAULT_IMAGE.to_string());
    let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/gdal");
    let mut docker = Command::new("docker");
    docker.args(["run", "--rm", "--network=none", "--workdir=/work"]);
    docker.arg(format!("--volume={}:/work", dir.display()));
    docker.arg(format!("--volume={}:/scripts:ro", scripts.display()));
    // Otherwise, the files would be owned by root.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let owner = std::fs::metadata(dir).unwrap();
        docker.arg(format!("--user={}:{}", owner.uid(), owner.gid()));
    }
    run(docker
        .args([&image, "python3", "/scripts/compare.py"])
        .args(args))
}

fn check(case: &str) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("gdal")
        .join(case);
    std::fs::create_dir_all(&dir).unwrap();

    // Prints the options to get the same zoom levels as GDAL.
    let options = compare_py(&dir, &["make", case]);
    run(Command::new(env!("CARGO_BIN_EXE_geotiff-to-pmtiles"))
        .current_dir(&dir)
        .args(["input.tif", "--output=ours.pmtiles", "--tile-format=png"])
        .args(options.split_whitespace()));
    print!("{}", compare_py(&dir, &["compare", case]));
}

macro_rules! cases {
    ($($(#[$attr:meta])* $case:ident,)*) => {$(
        #[test]
        #[ignore = "needs Docker"]
        $(#[$attr])*
        fn $case() {
            check(stringify!($case));
        }
    )*};
}

cases! {
    // CRSs
    utm,
    geographic,
    web_mercator,
    datum_shift,
    lambert,
    us_survey_feet,
    polar,
    world,
    world_0_to_360,
    antimeridian,
    antimeridian_projected,

    // Georeferencing
    pixel_is_point,
    rotated,
    south_up,
    non_square_pixels,

    // Pixel formats
    gray,
    gray_alpha,
    rgba,
    rgb_and_extra_band,
    nodata,
    min_is_white,
    jpeg_ycbcr,
    lzw_predictor_tiled,
    big_endian,
    cog,

    nearest,
}

// Known bugs. Once one is fixed, its test fails. Move it to the list above then.
cases! {
    // Pixels 0 and 511 of a tile are sampled on its edges, not half a pixel inside of them.
    #[should_panic(expected = "FAIL stretch")]
    stretch,
    // The transparency mask, which is in an IFD of its own, is ignored.
    #[should_panic(expected = "FAIL coverage")]
    internal_mask,
    // The 2nd band is used as alpha even if ExtraSamples says that it isn't.
    #[should_panic(expected = "FAIL coverage")]
    gray_and_extra_band,
    // Samples of less than 8 bits are not unpacked.
    #[should_panic(expected = "FAIL coverage")]
    four_bits,
    // Each strip or tile of the TIFF is normalized to 0..=255 by its own range.
    #[should_panic(expected = "FAIL colour")]
    sixteen_bits,
    // Blocks that are left out of the file can't be read.
    #[should_panic(expected = "corrupt deflate stream")]
    sparse,
}
