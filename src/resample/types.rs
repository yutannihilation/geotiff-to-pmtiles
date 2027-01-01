use std::path::PathBuf;
use std::str::FromStr;

use super::Crs;

/// Half of the width of the world in Web Mercator metres, i.e. x of 180°.
pub(crate) const ORIGIN_SHIFT: f64 = 20_037_508.342_789_244;

/// Width of the world in Web Mercator metres.
pub(crate) const WORLD_WIDTH: f64 = 2.0 * ORIGIN_SHIFT;

/// The equivalent of a Web Mercator `x` nearest to `reference`.
pub(crate) fn nearest_x(x: f64, reference: f64) -> f64 {
    x + WORLD_WIDTH * ((reference - x) / WORLD_WIDTH).round()
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Pt {
    pub(crate) x: f64,
    pub(crate) y: f64,
}

pub(crate) fn lerp(a: Pt, b: Pt, t: f64) -> Pt {
    Pt {
        x: a.x + (b.x - a.x) * t,
        y: a.y + (b.y - a.y) * t,
    }
}

/// Axis-aligned bounds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Bounds {
    pub(crate) min_x: f64,
    pub(crate) min_y: f64,
    pub(crate) max_x: f64,
    pub(crate) max_y: f64,
}

impl Bounds {
    pub(crate) const EMPTY: Self = Self {
        min_x: f64::INFINITY,
        min_y: f64::INFINITY,
        max_x: f64::NEG_INFINITY,
        max_y: f64::NEG_INFINITY,
    };

    pub(crate) fn of_points(points: impl IntoIterator<Item = Pt>) -> Self {
        points.into_iter().fold(Self::EMPTY, |bounds, p| {
            bounds.union(Self {
                min_x: p.x,
                min_y: p.y,
                max_x: p.x,
                max_y: p.y,
            })
        })
    }

    pub(crate) fn union(self, other: Self) -> Self {
        Self {
            min_x: self.min_x.min(other.min_x),
            min_y: self.min_y.min(other.min_y),
            max_x: self.max_x.max(other.max_x),
            max_y: self.max_y.max(other.max_y),
        }
    }

    pub(crate) fn intersects(&self, tile: &TileBounds) -> bool {
        tile.ul.x <= self.max_x
            && tile.lr.x >= self.min_x
            && tile.lr.y <= self.max_y
            && tile.ul.y >= self.min_y
    }

    /// Split bounds in Web Mercator, which can be outside of the world, and move the parts
    /// into the world. Returns them with the distance to move them back. A part up to
    /// `tolerance` wide at the west or east end is dropped.
    pub(crate) fn split_at_antimeridian(self, tolerance: f64) -> impl Iterator<Item = (f64, Self)> {
        let first = ((self.min_x + tolerance + ORIGIN_SHIFT) / WORLD_WIDTH).floor() as i64;
        let last = ((self.max_x - tolerance + ORIGIN_SHIFT) / WORLD_WIDTH).ceil() as i64 - 1;
        // `last` can be less than `first` if the tolerance is half of the width or more
        (first..=last.max(first)).map(move |world| {
            let x_shift = world as f64 * WORLD_WIDTH;
            let part = Self {
                min_x: (self.min_x - x_shift).max(-ORIGIN_SHIFT),
                max_x: (self.max_x - x_shift).min(ORIGIN_SHIFT),
                ..self
            };
            (x_shift, part)
        })
    }
}

/// West and east end of the smallest arc around the world that contains all `bounds`,
/// which are in Web Mercator and inside of the world. The east end is beyond the
/// antimeridian if the arc crosses it.
pub(crate) fn smallest_arc(bounds: impl IntoIterator<Item = Bounds>) -> (f64, f64) {
    let mut ranges: Vec<_> = bounds.into_iter().map(|b| (b.min_x, b.max_x)).collect();
    ranges.sort_by(|a, b| a.0.total_cmp(&b.0));
    let west = ranges.iter().map(|r| r.0).fold(f64::INFINITY, f64::min);
    let east = ranges.iter().map(|r| r.1).fold(f64::NEG_INFINITY, f64::max);

    // The arc is what the largest gap leaves. Start with the gap at the antimeridian.
    let mut arc = (west, east);
    let mut reached = west;
    for (min_x, max_x) in ranges {
        let other = (min_x, reached + WORLD_WIDTH);
        // A metre is less than any gap that matters, but more than rounding errors
        if other.1 - other.0 < arc.1 - arc.0 - 1.0 {
            arc = other;
        }
        reached = reached.max(max_x);
    }
    arc
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum GeoTransform {
    TiePointAndPixelScale {
        raster_x: f64,
        raster_y: f64,
        model_x: f64,
        model_y: f64,
        scale_x: f64,
        scale_y: f64,
    },
    Affine {
        t0: f64,
        t1: f64,
        t2: f64,
        t3: f64,
        t4: f64,
        t5: f64,
    },
}

impl GeoTransform {
    pub(crate) fn apply(self, p: Pt) -> Pt {
        match self {
            GeoTransform::TiePointAndPixelScale {
                raster_x,
                raster_y,
                model_x,
                model_y,
                scale_x,
                scale_y,
            } => Pt {
                x: (p.x - raster_x) * scale_x + model_x,
                y: (p.y - raster_y) * -scale_y + model_y,
            },
            GeoTransform::Affine {
                t0,
                t1,
                t2,
                t3,
                t4,
                t5,
            } => Pt {
                x: p.x * t0 + p.y * t1 + t2,
                y: p.x * t3 + p.y * t4 + t5,
            },
        }
    }

    pub(crate) fn invert(self) -> Result<Self, Box<dyn std::error::Error>> {
        match self {
            GeoTransform::TiePointAndPixelScale {
                raster_x,
                raster_y,
                model_x,
                model_y,
                scale_x,
                scale_y,
            } => {
                if scale_x == 0.0 || scale_y == 0.0 {
                    return Err("invalid tie-point transform: zero scale".into());
                }
                Ok(GeoTransform::TiePointAndPixelScale {
                    raster_x: model_x,
                    raster_y: model_y,
                    model_x: raster_x,
                    model_y: raster_y,
                    scale_x: 1.0 / scale_x,
                    scale_y: 1.0 / scale_y,
                })
            }
            GeoTransform::Affine {
                t0,
                t1,
                t2,
                t3,
                t4,
                t5,
            } => {
                let det = t0 * t4 - t1 * t3;
                if det.abs() < 1e-15 {
                    return Err("affine transform is not invertible".into());
                }
                Ok(GeoTransform::Affine {
                    t0: t4 / det,
                    t1: -t1 / det,
                    t2: (t1 * t5 - t2 * t4) / det,
                    t3: -t3 / det,
                    t4: t0 / det,
                    t5: (-t0 * t5 + t2 * t3) / det,
                })
            }
        }
    }

    /// Convert a transform whose integer raster coordinates are pixel corners into one whose
    /// integer raster coordinates are pixel centers.
    pub(crate) fn corner_to_center(mut self) -> Self {
        let first_center = self.apply(Pt { x: 0.5, y: 0.5 });
        match &mut self {
            GeoTransform::TiePointAndPixelScale {
                raster_x, raster_y, ..
            } => {
                *raster_x -= 0.5;
                *raster_y -= 0.5;
            }
            GeoTransform::Affine { t2, t5, .. } => {
                *t2 = first_center.x;
                *t5 = first_center.y;
            }
        }
        self
    }
}

/// A nodata value as it is written in a tag or on the command line.
#[derive(Debug, Clone, Copy)]
pub(crate) struct NoDataValue {
    pub(crate) float: f64,
    /// `None` if it is not an integer. `float` is not exact for large 64-bit integers.
    pub(crate) integer: Option<i128>,
}

impl From<f64> for NoDataValue {
    fn from(float: f64) -> Self {
        Self {
            float,
            integer: (float.fract() == 0.0).then_some(float as i128),
        }
    }
}

impl FromStr for NoDataValue {
    type Err = std::num::ParseFloatError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let value = Self::from(s.parse::<f64>()?);
        Ok(Self {
            integer: s.parse().ok().or(value.integer),
            ..value
        })
    }
}

/// Values of a nodata pixel in RGB, as they are in the input file. Gray is R = G = B.
#[derive(Debug, Clone, Copy)]
pub(crate) struct NoDataSpec(pub(crate) [NoDataValue; 3]);

pub(crate) struct Georef {
    pub(crate) source_crs: Crs,
    /// Raster → source CRS. Pixel centers are at integer raster coordinates for all inputs.
    pub(crate) forward: GeoTransform,
}

#[cfg(test)]
impl Georef {
    /// Raster whose upper-left corner is at `upper_left`.
    pub(crate) fn north_up(
        crs: &str,
        upper_left: (f64, f64),
        (scale_x, scale_y): (f64, f64),
    ) -> Self {
        Self {
            source_crs: Crs::parse(crs).unwrap(),
            forward: GeoTransform::TiePointAndPixelScale {
                raster_x: 0.0,
                raster_y: 0.0,
                model_x: upper_left.0,
                model_y: upper_left.1,
                scale_x,
                scale_y,
            }
            .corner_to_center(),
        }
    }
}

pub(crate) struct SourceMetadata {
    pub(crate) path: PathBuf,
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) georef: Georef,
    pub(crate) gdal_nodata: Option<String>,
}

pub(crate) fn zoom_for_tile_size(required_size: f64) -> u8 {
    const MAX_ZOOM: u8 = 24;

    // Search from fine -> coarse and return first zoom whose tile edge can cover required size.
    for z in (0..=MAX_ZOOM).rev() {
        let tile_size = WORLD_WIDTH / (1_u32 << z) as f64;
        if tile_size >= required_size {
            return z;
        }
    }

    0
}

pub(crate) fn webmerc_to_tile(x: f64, y: f64, z: u8) -> (u32, u32) {
    let n = (1_u32 << z) as f64;

    // Clamp to avoid mapping exact world boundary to out-of-range tile index (n).
    let x_norm = ((x + ORIGIN_SHIFT) / WORLD_WIDTH).clamp(0.0, 1.0 - f64::EPSILON);
    let y_norm = ((ORIGIN_SHIFT - y) / WORLD_WIDTH).clamp(0.0, 1.0 - f64::EPSILON);

    let xtile = (x_norm * n).floor() as u32;
    let ytile = (y_norm * n).floor() as u32;

    (xtile, ytile)
}

/// Piecewise-bilinear approximation of the mapping from output tile UV space
/// into source raster pixel space.
///
/// UV space is the unit square over one output tile: `(0, 0)` is the tile's
/// upper-left corner, `(1, 1)` its lower-right corner. The tile is split into
/// `cells × cells` equal cells; every cell corner carries the exact source
/// pixel position, and positions inside a cell are bilinearly interpolated.
///
/// The grid is built by [`TileMapping::refine`], which doubles `cells` until
/// the interpolation error measured at cell midpoints drops below a threshold
/// expressed in output pixels, so the accuracy is bounded regardless of zoom
/// level, latitude, or source CRS.
///
/// A coarse tile can reach far outside the area where the source CRS is usable.
/// Cells there have no source position and are rendered as transparent.
#[derive(Debug, Clone)]
pub(crate) struct TileMapping {
    cells: usize,
    /// `(cells + 1)²` control points, row-major: index `j * (cells + 1) + i`
    /// holds the source position of UV `(i / cells, j / cells)`, or NaN if it
    /// can't be projected.
    grid: Vec<Pt>,
    /// `cells²` flags, row-major: whether the cell has a source position.
    usable: Vec<bool>,
}

impl TileMapping {
    /// Upper bound for `cells`; refinement stops here even if the error target
    /// is not met (this only happens for very coarse tiles).
    pub(crate) const MAX_CELLS: usize = 64;

    /// Build a mapping by adaptive refinement.
    ///
    /// * `exact(u, v)` evaluates the exact UV → source pixel mapping.
    /// * `max_error_out_px` is the tolerated interpolation error in output
    ///   pixels; it is converted to source pixels with the tile's smallest
    ///   edge scale, which is conservative for anisotropic mappings.
    /// * `tile_size_px` is the output tile edge length in pixels.
    ///
    /// Returns the coarsest power-of-two grid whose error is within the
    /// threshold, or a `MAX_CELLS` grid if the threshold is never met.
    ///
    /// If `exact` fails at some points, the grid is refined to `MAX_CELLS` so
    /// that only the cells touching those points are lost. It is an error if no
    /// cell is left or if the whole tile collapses to a point.
    pub(crate) fn refine<E>(
        max_error_out_px: f64,
        tile_size_px: usize,
        mut exact: E,
    ) -> Result<Self, Box<dyn std::error::Error>>
    where
        E: FnMut(f64, f64) -> Result<Pt, Box<dyn std::error::Error>>,
    {
        let mut first_failure = None;
        let mut exact = |u, v| {
            exact(u, v).unwrap_or_else(|e| {
                first_failure.get_or_insert(e);
                Pt {
                    x: f64::NAN,
                    y: f64::NAN,
                }
            })
        };
        let distance = |a: Pt, b: Pt| (b.x - a.x).hypot(b.y - a.y);

        let mut mapping = Self::new(
            1,
            vec![
                exact(0.0, 0.0),
                exact(1.0, 0.0),
                exact(0.0, 1.0),
                exact(1.0, 1.0),
            ],
        );
        // In source pixels, set in the first pass
        let mut threshold = 0.0;

        while mapping.cells < Self::MAX_CELLS {
            let fine = mapping.cells * 2;
            let stride = fine + 1;
            let mut fine_grid = vec![Pt { x: 0.0, y: 0.0 }; stride * stride];
            // Infinite if any point failed, so that the refinement goes on.
            let mut max_err = 0.0_f64;
            let mut update_max_err = |p: Pt, u: f64, v: f64| {
                let err = distance(p, mapping.eval(u, v));
                max_err = max_err.max(if err.is_nan() { f64::INFINITY } else { err });
            };
            for j in 0..=fine {
                for i in 0..=fine {
                    let idx = j * stride + i;
                    if i % 2 == 0 && j % 2 == 0 {
                        fine_grid[idx] = mapping.point(i / 2, j / 2);
                        continue;
                    }
                    let u = i as f64 / fine as f64;
                    let v = j as f64 / fine as f64;
                    let p = exact(u, v);
                    update_max_err(p, u, v);
                    fine_grid[idx] = p;
                }
            }
            if mapping.cells == 1 {
                // If the mapping is symmetric about the tile center (e.g. the equator at
                // z0), the error is zero at every midpoint. Check other points as well.
                for (u, v) in [(0.25, 0.25), (0.75, 0.25), (0.25, 0.75), (0.75, 0.75)] {
                    update_max_err(exact(u, v), u, v);
                }

                // Source pixels per output pixel, taken from the shortest tile edge so the
                // threshold is never looser than the visible error in any direction.
                // Edges are measured via their midpoints, because the ends can be the
                // same place (180°W and 180°E at z0).
                let p = |i: usize, j: usize| fine_grid[j * stride + i];
                let edge = |a, mid, b| distance(a, mid) + distance(mid, b);
                let shortest = [
                    edge(p(0, 0), p(1, 0), p(2, 0)),
                    edge(p(0, 2), p(1, 2), p(2, 2)),
                    edge(p(0, 0), p(0, 1), p(0, 2)),
                    edge(p(2, 0), p(2, 1), p(2, 2)),
                ]
                .into_iter()
                // Not true for NaN, i.e. edges with a failed point
                .filter(|length| *length > 0.0)
                .reduce(f64::min);
                if shortest.is_none() && max_err.is_finite() {
                    return Err(
                        "degenerate tile mapping: tile collapses in source raster space".into(),
                    );
                }
                let scale = shortest.unwrap_or(0.0) / tile_size_px as f64;
                threshold = max_error_out_px * scale;
            }
            if max_err <= threshold {
                break;
            }
            mapping = Self::new(fine, fine_grid);
            // The error can't be measured if some points failed.
            if mapping.cells == Self::MAX_CELLS && max_err.is_finite() {
                eprintln!(
                    "warning: reprojection grid reached {} cells with error {max_err:.3} source px (target {threshold:.3}); using it anyway",
                    Self::MAX_CELLS
                );
            }
        }

        if mapping.has_usable_cell() {
            Ok(mapping)
        } else {
            Err(first_failure.unwrap_or_else(|| "tile has no source position".into()))
        }
    }

    fn new(cells: usize, grid: Vec<Pt>) -> Self {
        let mut mapping = Self {
            cells,
            grid,
            usable: vec![true; cells * cells],
        };
        // The center is finite only if all corners are.
        mapping.retain_cells(|_, _, p| p.x.is_finite() && p.y.is_finite());
        mapping
    }

    /// Drop the cells for which `is_usable(u, v, position)` is false, where `(u, v)`
    /// is the center of the cell and `position` its interpolated source position.
    pub(crate) fn retain_cells(&mut self, mut is_usable: impl FnMut(f64, f64, Pt) -> bool) {
        for j in 0..self.cells {
            for i in 0..self.cells {
                if self.is_usable(i, j) {
                    let u = (i as f64 + 0.5) / self.cells as f64;
                    let v = (j as f64 + 0.5) / self.cells as f64;
                    self.usable[j * self.cells + i] = is_usable(u, v, self.eval(u, v));
                }
            }
        }
    }

    /// Whether the cell in column `i` and row `j` has a source position.
    pub(crate) fn is_usable(&self, i: usize, j: usize) -> bool {
        self.usable[j * self.cells + i]
    }

    pub(crate) fn has_usable_cell(&self) -> bool {
        self.usable.contains(&true)
    }

    /// Control points of the cell in column `i` and row `j`: upper-left,
    /// upper-right, lower-left, and lower-right.
    pub(crate) fn corners(&self, i: usize, j: usize) -> [Pt; 4] {
        [
            self.point(i, j),
            self.point(i + 1, j),
            self.point(i, j + 1),
            self.point(i + 1, j + 1),
        ]
    }

    /// [`Self::corners`] of all usable cells.
    pub(crate) fn usable_cells(&self) -> impl Iterator<Item = [Pt; 4]> + '_ {
        let n = self.cells;
        (0..n * n)
            .filter(|idx| self.usable[*idx])
            .map(move |idx| self.corners(idx % n, idx / n))
    }

    pub(crate) fn cells(&self) -> usize {
        self.cells
    }

    /// Control point at grid indices `(i, j)`, i.e. UV `(i / cells, j / cells)`.
    pub(crate) fn point(&self, i: usize, j: usize) -> Pt {
        self.grid[j * (self.cells + 1) + i]
    }

    /// Index of the cell column/row containing `t ∈ [0, 1]`, clamped so `t = 1`
    /// belongs to the last cell.
    pub(crate) fn cell_index(&self, t: f64) -> usize {
        ((t * self.cells as f64).floor().max(0.0) as usize).min(self.cells - 1)
    }

    /// Left and right cell-boundary positions of cell column `cu` at UV row `v`,
    /// i.e. the vertical interpolation along the two cell edges bounding the row.
    pub(crate) fn row_segment(&self, v: f64, cu: usize) -> (Pt, Pt) {
        let cv = self.cell_index(v);
        let lv = v * self.cells as f64 - cv as f64;
        let left = lerp(self.point(cu, cv), self.point(cu, cv + 1), lv);
        let right = lerp(self.point(cu + 1, cv), self.point(cu + 1, cv + 1), lv);
        (left, right)
    }

    /// Interpolated source position of UV `(u, v)`.
    pub(crate) fn eval(&self, u: f64, v: f64) -> Pt {
        let cu = self.cell_index(u);
        let lu = u * self.cells as f64 - cu as f64;
        let (left, right) = self.row_segment(v, cu);
        lerp(left, right, lu)
    }

    /// Axis-aligned bounding box of all usable cells in source pixel space.
    pub(crate) fn bbox(&self) -> Bounds {
        Bounds::of_points(self.usable_cells().flatten())
    }
}

pub(crate) struct TileBounds {
    pub(crate) ul: Pt,
    pub(crate) ur: Pt,
    pub(crate) lr: Pt,
    pub(crate) ll: Pt,
}

impl TileBounds {
    /// The same tile moved along x. The result can be outside of the world.
    pub(crate) fn shifted_x(&self, dx: f64) -> Self {
        let shift = |p: Pt| Pt { x: p.x + dx, ..p };
        Self {
            ul: shift(self.ul),
            ur: shift(self.ur),
            lr: shift(self.lr),
            ll: shift(self.ll),
        }
    }
}

pub(crate) fn tile_bounds_webmerc(z: u8, x: u32, y: u32) -> TileBounds {
    let n = (1_u32 << z) as f64;
    let tile_size = WORLD_WIDTH / n;

    let min_x = -ORIGIN_SHIFT + x as f64 * tile_size;
    let max_x = min_x + tile_size;
    let max_y = ORIGIN_SHIFT - y as f64 * tile_size;
    let min_y = max_y - tile_size;

    TileBounds {
        ul: Pt { x: min_x, y: max_y },
        ur: Pt { x: max_x, y: max_y },
        lr: Pt { x: max_x, y: min_y },
        ll: Pt { x: min_x, y: min_y },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-9, "{a} != {b}");
    }

    #[test]
    fn smallest_arc_crosses_the_antimeridian_if_shorter() {
        let arc = |ranges: &[(f64, f64)]| {
            let x = |lon: f64| lon / 360.0 * WORLD_WIDTH;
            let bounds = ranges.iter().map(|(west, east)| Bounds {
                min_x: x(*west),
                max_x: x(*east),
                ..Bounds::EMPTY
            });
            let (west, east) = smallest_arc(bounds);
            let deg = |x: f64| (x / WORLD_WIDTH * 360.0 * 1e6).round() / 1e6;
            (deg(west), deg(east))
        };
        assert_eq!(arc(&[(10.0, 20.0)]), (10.0, 20.0));
        assert_eq!(arc(&[(0.0, 10.0), (-10.0, 0.0)]), (-10.0, 10.0));
        assert_eq!(arc(&[(170.0, 180.0), (-180.0, -170.0)]), (170.0, 190.0));
        assert_eq!(arc(&[(-170.0, -160.0), (150.0, 160.0)]), (150.0, 200.0));
        // The second range is inside of the first.
        assert_eq!(arc(&[(-90.0, 90.0), (-80.0, -70.0)]), (-90.0, 90.0));
        // The whole world, also with a rounding error at the seam
        assert_eq!(arc(&[(-180.0, 180.0)]), (-180.0, 180.0));
        assert_eq!(arc(&[(1e-9, 180.0), (-180.0, 0.0)]), (-180.0, 180.0));
    }

    #[test]
    fn affine_transform_apply_and_invert_roundtrip() {
        let t = GeoTransform::Affine {
            t0: 2.0,
            t1: 1.0,
            t2: 10.0,
            t3: -1.0,
            t4: 3.0,
            t5: 20.0,
        };
        let p = Pt { x: 5.0, y: -2.0 };
        let mapped = t.apply(p);
        let inv = t.invert().expect("invertible affine");
        let roundtrip = inv.apply(mapped);
        assert_close(roundtrip.x, p.x);
        assert_close(roundtrip.y, p.y);
    }

    #[test]
    fn corner_to_center_moves_integers_to_pixel_centers() {
        let affine = GeoTransform::Affine {
            t0: 2.0,
            t1: 1.0,
            t2: 10.0,
            t3: -1.0,
            t4: 3.0,
            t5: 20.0,
        };
        let tie_point = GeoTransform::TiePointAndPixelScale {
            raster_x: 3.0,
            raster_y: 4.0,
            model_x: 100.0,
            model_y: 200.0,
            scale_x: 2.0,
            scale_y: 5.0,
        };
        for t in [affine, tie_point] {
            let expected = t.apply(Pt { x: 7.5, y: 2.5 });
            let p = t.corner_to_center().apply(Pt { x: 7.0, y: 2.0 });
            assert_close(p.x, expected.x);
            assert_close(p.y, expected.y);
        }
    }

    #[test]
    fn affine_transform_non_invertible_errors() {
        let singular = GeoTransform::Affine {
            t0: 1.0,
            t1: 2.0,
            t2: 0.0,
            t3: 2.0,
            t4: 4.0,
            t5: 0.0,
        };
        assert!(singular.invert().is_err());
    }

    #[test]
    fn tiepoint_transform_apply_and_invert_roundtrip() {
        let t = GeoTransform::TiePointAndPixelScale {
            raster_x: 100.0,
            raster_y: 200.0,
            model_x: 1000.0,
            model_y: 2000.0,
            scale_x: 2.0,
            scale_y: 4.0,
        };
        let p = Pt { x: 110.0, y: 210.0 };
        let mapped = t.apply(p);
        let inv = t.invert().expect("invertible tiepoint");
        let roundtrip = inv.apply(mapped);
        assert_close(roundtrip.x, p.x);
        assert_close(roundtrip.y, p.y);
    }

    #[test]
    fn tiepoint_transform_zero_scale_errors() {
        let t = GeoTransform::TiePointAndPixelScale {
            raster_x: 0.0,
            raster_y: 0.0,
            model_x: 0.0,
            model_y: 0.0,
            scale_x: 0.0,
            scale_y: 1.0,
        };
        assert!(t.invert().is_err());
    }

    #[test]
    fn zoom_for_tile_size_respects_bounds() {
        assert_eq!(zoom_for_tile_size(WORLD_WIDTH), 0);

        let tile_size_z10 = WORLD_WIDTH / (1_u32 << 10) as f64;
        let tile_size_z11 = WORLD_WIDTH / (1_u32 << 11) as f64;
        assert_eq!(zoom_for_tile_size(tile_size_z10), 10);
        assert_eq!(zoom_for_tile_size(tile_size_z11 + 1.0), 10);
    }

    #[test]
    fn webmerc_to_tile_clamps_world_edges() {
        let (x0, y0) = webmerc_to_tile(-ORIGIN_SHIFT, ORIGIN_SHIFT, 2);
        assert_eq!((x0, y0), (0, 0));

        let (x1, y1) = webmerc_to_tile(ORIGIN_SHIFT, -ORIGIN_SHIFT, 2);
        assert_eq!((x1, y1), (3, 3));
    }

    fn dense_max_error(mapping: &TileMapping, exact: impl Fn(f64, f64) -> Pt) -> f64 {
        let mut worst = 0.0_f64;
        for j in 0..=256 {
            for i in 0..=256 {
                let (u, v) = (i as f64 / 256.0, j as f64 / 256.0);
                let p = exact(u, v);
                let q = mapping.eval(u, v);
                worst = worst.max((p.x - q.x).hypot(p.y - q.y));
            }
        }
        worst
    }

    #[test]
    fn tile_mapping_affine_needs_single_cell() {
        // Rotated + scaled affine mapping is reproduced exactly by one bilinear cell.
        let exact = |u: f64, v: f64| Pt {
            x: 100.0 + 300.0 * u - 50.0 * v,
            y: 20.0 + 40.0 * u + 280.0 * v,
        };
        let m = TileMapping::refine(0.125, 512, |u, v| Ok(exact(u, v))).unwrap();
        assert_eq!(m.cells(), 1);
        assert!(dense_max_error(&m, exact) < 1e-9);
        let Bounds {
            min_x,
            min_y,
            max_x,
            max_y,
        } = m.bbox();
        assert_close(min_x, 50.0);
        assert_close(max_x, 400.0);
        assert_close(min_y, 20.0);
        assert_close(max_y, 340.0);
    }

    #[test]
    fn tile_mapping_refines_until_error_is_below_threshold() {
        // y is quadratic in v: a single cell is off by 10 source px at v = 0.5.
        // Edge scale is 1 source px per output px, so the threshold is 0.125 px;
        // error shrinks 4x per subdivision -> 10/64 > 0.125 >= 10/256 -> 16 cells.
        let exact = |u: f64, v: f64| Pt {
            x: 512.0 * u,
            y: 512.0 * v + 40.0 * v * v,
        };
        let m = TileMapping::refine(0.125, 512, |u, v| Ok(exact(u, v))).unwrap();
        assert_eq!(m.cells(), 16);
        assert!(dense_max_error(&m, exact) <= 0.125);

        // A coarser tolerance stops earlier.
        let coarse = TileMapping::refine(1.0, 512, |u, v| Ok(exact(u, v))).unwrap();
        assert_eq!(coarse.cells(), 4);
        assert!(dense_max_error(&coarse, exact) <= 1.0);
    }

    #[test]
    fn tile_mapping_threshold_scales_with_source_resolution() {
        // Same shape as above but the source has 8 px per output px, so the same
        // 0.125 output px tolerance allows 1 source px of error -> 4 cells.
        let exact = |u: f64, v: f64| Pt {
            x: 4096.0 * u,
            y: 4096.0 * v + 40.0 * v * v,
        };
        let m = TileMapping::refine(0.125, 512, |u, v| Ok(exact(u, v))).unwrap();
        assert_eq!(m.cells(), 4);
    }

    #[test]
    fn tile_mapping_stops_at_max_cells() {
        let exact = |u: f64, v: f64| Pt {
            x: 512.0 * u,
            y: 512.0 * v + 1.0e6 * v * v,
        };
        let m = TileMapping::refine(0.125, 512, |u, v| Ok(exact(u, v))).unwrap();
        assert_eq!(m.cells(), TileMapping::MAX_CELLS);
    }

    #[test]
    fn tile_mapping_rejects_tiles_without_source_position() {
        let collapsed = TileMapping::refine(0.125, 512, |_, _| Ok(Pt { x: 1.0, y: 1.0 }));
        assert!(collapsed.unwrap_err().to_string().contains("degenerate"));

        let failing = TileMapping::refine(0.125, 512, |_, _| Err("out of domain".into()));
        assert_eq!(failing.unwrap_err().to_string(), "out of domain");
    }

    #[test]
    fn tile_mapping_loses_only_cells_next_to_failed_points() {
        let exact = |u: f64, v: f64| Pt {
            x: 512.0 * u,
            y: 512.0 * v,
        };
        // Fails at a corner of the tile, and at a point that is found only by refinement
        let m = TileMapping::refine(0.125, 512, |u, v| {
            if (u, v) == (0.0, 0.0) || (u, v) == (0.5, 0.25) {
                Err("out of projection domain".into())
            } else {
                Ok(exact(u, v))
            }
        })
        .unwrap();
        let n = TileMapping::MAX_CELLS;
        assert_eq!(m.cells(), n);
        let unusable: Vec<_> = (0..n * n)
            .map(|idx| (idx % n, idx / n))
            .filter(|&(i, j)| !m.is_usable(i, j))
            .collect();
        assert_eq!(unusable, [(0, 0), (31, 15), (32, 15), (31, 16), (32, 16)]);
        assert_eq!(m.usable_cells().count(), n * n - 5);
        let expected = Bounds {
            min_x: 0.0,
            min_y: 0.0,
            max_x: 512.0,
            max_y: 512.0,
        };
        assert_eq!(m.bbox(), expected);
        let p = m.eval(0.3, 0.7);
        assert_close(p.x, 512.0 * 0.3);
        assert_close(p.y, 512.0 * 0.7);
    }

    #[test]
    fn tile_mapping_refines_when_error_is_zero_at_first_midpoints() {
        // Symmetric about the center like Web Mercator -> latitude at z0
        let exact = |u: f64, v: f64| Pt {
            x: 512.0 * u,
            y: 512.0 * v + 40.0 * (std::f64::consts::TAU * v).sin(),
        };
        let m = TileMapping::refine(0.125, 512, |u, v| Ok(exact(u, v))).unwrap();
        assert!(dense_max_error(&m, exact) <= 0.125);
    }

    #[test]
    fn tile_mapping_accepts_edges_that_end_where_they_start() {
        // Polar projection at z0: the upper and lower edges are full circles
        let exact = |u: f64, v: f64| {
            let (sin, cos) = (std::f64::consts::TAU * u).sin_cos();
            let r = 100.0 + 1000.0 * v;
            Pt {
                x: r * sin,
                y: r * cos,
            }
        };
        let m = TileMapping::refine(1.0, 512, |u, v| Ok(exact(u, v))).unwrap();
        assert!(m.cells() > 1);
        assert_eq!(m.usable_cells().count(), m.cells() * m.cells());
        // Sagitta of a 1/64 arc of the larger circle
        assert!(dense_max_error(&m, exact) < 1.4);
    }

    #[test]
    fn tile_mapping_eval_is_continuous_across_cells_and_hits_control_points() {
        let exact = |u: f64, v: f64| Pt {
            x: 512.0 * u + 30.0 * u * u,
            y: 512.0 * v + 40.0 * v * v,
        };
        let m = TileMapping::refine(0.125, 512, |u, v| Ok(exact(u, v))).unwrap();
        let n = m.cells();
        for j in 0..=n {
            for i in 0..=n {
                let (u, v) = (i as f64 / n as f64, j as f64 / n as f64);
                let p = m.eval(u, v);
                let e = exact(u, v);
                assert_close(p.x, e.x);
                assert_close(p.y, e.y);
            }
        }
        // Approaching a cell boundary from both sides gives the same position.
        let b = 1.0 / n as f64;
        let left = m.eval(b - 1e-12, 0.3);
        let right = m.eval(b + 1e-12, 0.3);
        assert!((left.x - right.x).abs() < 1e-6 && (left.y - right.y).abs() < 1e-6);
    }

    #[test]
    fn tile_bounds_for_world_tile_are_correct() {
        let b = tile_bounds_webmerc(0, 0, 0);
        assert_close(b.ul.x, -ORIGIN_SHIFT);
        assert_close(b.ul.y, ORIGIN_SHIFT);
        assert_close(b.lr.x, ORIGIN_SHIFT);
        assert_close(b.lr.y, -ORIGIN_SHIFT);
    }
}
