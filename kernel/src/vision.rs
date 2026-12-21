//! Local fixed-scale icon matching. Accepts a granted frame, never captures
//! a desktop or emits a physical effect. BGRA alpha is not a color channel.
use crate::{frames::Frame, roi::Roi};

pub struct Icon {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    tolerance: u8,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Detection {
    pub(crate) pool_id: u64,
    pub bounds: Roi,
    pub frame: u64,
    pub captured_us: u64,
}
impl Detection {
    pub fn center(&self) -> (i32, i32) {
        let (w, h) = self.bounds.dimensions();
        self.bounds.desktop(w / 2, h / 2).unwrap()
    }
    /// Stamp a candidate found in `frame`. Reviewed detection code can bind a
    /// box to a real frame, never supply a pool, sequence or capture time.
    pub fn mint(frame: &Frame, bounds: Roi) -> Option<Self> {
        frame.rows(bounds)?.next()?;
        Some(Self {
            pool_id: frame.pool_id,
            bounds,
            frame: frame.sequence(),
            captured_us: frame.captured_us(),
        })
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Match {
    Missing,
    Ambiguous,
    Unique(Detection),
}

impl Icon {
    pub fn bgra(width: u32, height: u32, pixels: Vec<u8>, tolerance: u8) -> Option<Self> {
        if width == 0
            || height == 0
            || tolerance == 255
            || pixels.len()
                != (width as usize)
                    .checked_mul(height as usize)?
                    .checked_mul(4)?
        {
            return None;
        }
        Some(Self {
            width,
            height,
            pixels,
            tolerance,
        })
    }
    fn matches(&self, rows: &[&[u8]], x: usize) -> bool {
        let stride = self.width as usize * 4;
        let close = |a: u8, b: u8| a.abs_diff(b) <= self.tolerance;
        let first = &rows[0][x..x + 3];
        if !close(first[0], self.pixels[0])
            || !close(first[1], self.pixels[1])
            || !close(first[2], self.pixels[2])
        {
            return false;
        }
        for (row, pattern) in rows.iter().zip(self.pixels.chunks_exact(stride)) {
            if !self.row_matches(&row[x..x + stride], pattern) {
                return false;
            }
        }
        true
    }
    /// All candidate pixels must be inside the granted region.
    pub fn locate(&self, frame: &Frame, region: Roi) -> Option<Match> {
        let mut found = Match::Missing;
        self.scan(frame, region, |hit| {
            if found != Match::Missing {
                found = Match::Ambiguous;
                return false;
            }
            found = Match::Unique(hit);
            true
        })?;
        Some(found)
    }
    pub(crate) fn scan(
        &self,
        frame: &Frame,
        region: Roi,
        mut visit: impl FnMut(Detection) -> bool,
    ) -> Option<()> {
        let rows: Vec<_> = frame.rows(region)?.collect();
        let (w, h) = region.dimensions();
        if self.width > w || self.height > h {
            return Some(());
        }
        for y in 0..=h - self.height {
            for x in 0..=w - self.width {
                if self.matches(&rows[y as usize..], x as usize * 4) {
                    let (left, top) = region.desktop(x, y)?;
                    if !visit(Detection {
                        pool_id: frame.pool_id,
                        bounds: Roi::new(left, top, self.width, self.height)?,
                        frame: frame.sequence(),
                        captured_us: frame.captured_us(),
                    }) {
                        return Some(());
                    }
                }
            }
        }
        Some(())
    }
    /// Recheck the original box only. The adapter also owns window identity,
    /// the task policy and, for browser navigation, destination validation.
    pub fn recheck(
        &self,
        hit: Detection,
        current: &Frame,
        now: u64,
        max_age_us: u64,
    ) -> Option<(i32, i32)> {
        if current.pool_id != hit.pool_id
            || current.sequence() < hit.frame
            || current.captured_us() < hit.captured_us
            || now < current.captured_us()
            || now.checked_sub(hit.captured_us)? > max_age_us
            || hit.bounds.dimensions() != (self.width, self.height)
        {
            return None;
        }
        let mut rows = current.rows(hit.bounds)?;
        for pattern in self.pixels.chunks_exact(self.width as usize * 4) {
            if !self.row_matches(rows.next()?, pattern) {
                return None;
            }
        }
        Some(hit.center())
    }
    fn row_matches(&self, row: &[u8], pattern: &[u8]) -> bool {
        row.as_chunks::<4>()
            .0
            .iter()
            .zip(pattern.as_chunks::<4>().0.iter())
            .all(|(a, b)| {
                a[0].abs_diff(b[0]) <= self.tolerance
                    && a[1].abs_diff(b[1]) <= self.tolerance
                    && a[2].abs_diff(b[2]) <= self.tolerance
            })
    }
    /// Full ROI scan belongs on a worker. Only a unique match can mint a target.
    pub fn target(
        self: &std::sync::Arc<Self>,
        frame: &Frame,
        region: Roi,
        max_age_us: u64,
    ) -> Option<IconTarget> {
        let Match::Unique(hit) = self.locate(frame, region)? else {
            return None;
        };
        Some(IconTarget {
            icon: self.clone(),
            hit,
            max_age_us,
        })
    }
}

/// Single-use action input: no model-supplied coordinates or mutable detection.
pub struct IconTarget {
    pub(crate) icon: std::sync::Arc<Icon>,
    pub(crate) hit: Detection,
    pub(crate) max_age_us: u64,
}
