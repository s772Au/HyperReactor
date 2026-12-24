//! Physical pixels. Left/top inclusive, right/bottom exclusive. No local resampling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Roi {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
}
impl Roi {
    pub fn new(x: i32, y: i32, w: u32, h: u32) -> Option<Self> {
        if w == 0 || h == 0 {
            return None;
        }
        x.checked_add_unsigned(w - 1)?;
        y.checked_add_unsigned(h - 1)?;
        Some(Self { x, y, w, h })
    }
    pub fn dimensions(self) -> (u32, u32) {
        (self.w, self.h)
    }
    pub fn desktop(self, x: u32, y: u32) -> Option<(i32, i32)> {
        if x >= self.w || y >= self.h {
            return None;
        }
        Some((
            self.x.checked_add_unsigned(x)?,
            self.y.checked_add_unsigned(y)?,
        ))
    }
    /// Relative to the actual image dimensions supplied to this transform.
    pub fn map_pixel(self, x: u32, y: u32, encoded_w: u32, encoded_h: u32) -> Option<(i32, i32)> {
        if x >= encoded_w || y >= encoded_h {
            return None;
        }
        let scale = |i: u32, n: u32, d: u32| {
            (((2 * u128::from(i) + 1) * u128::from(n)) / (2 * u128::from(d))) as u32
        };
        self.desktop(scale(x, self.w, encoded_w), scale(y, self.h, encoded_h))
    }

    /// Borrow disjoint BGRA rows, respecting row padding and negative monitor origins.
    pub fn rows(
        self,
        frame: Self,
        data: &[u8],
        stride: usize,
    ) -> Option<impl Iterator<Item = &[u8]>> {
        let dx = self.x.checked_sub(frame.x)? as u32;
        let dy = self.y.checked_sub(frame.y)? as u32;
        if dx.checked_add(self.w)? > frame.w
            || dy.checked_add(self.h)? > frame.h
            || stride < (frame.w as usize).checked_mul(4)?
        {
            return None;
        }
        let start = (dy as usize)
            .checked_mul(stride)?
            .checked_add(dx as usize * 4)?;
        let width = self.w as usize * 4;
        let end = start
            .checked_add((self.h as usize - 1).checked_mul(stride)?)?
            .checked_add(width)?;
        let bytes = data.get(start..end)?;
        Some(bytes.chunks(stride).map(move |row| &row[..width]))
    }
}

impl Roi {
    fn edges(self) -> (i64, i64, i64, i64) {
        let (x, y) = (i64::from(self.x), i64::from(self.y));
        (x, y, x + i64::from(self.w), y + i64::from(self.h))
    }
    #[cfg(windows)]
    pub(crate) fn intersection(self, other: Self) -> Option<Self> {
        let (l, t, r, b) = self.edges();
        let (x, y, u, v) = other.edges();
        let left = l.max(x);
        let top = t.max(y);
        Self::new(left as i32, top as i32, (r.min(u) - left).try_into().ok()?,
            (b.min(v) - top).try_into().ok()?)
    }

    pub(crate) fn contains(self, other: Self) -> bool {
        let (l, t, r, b) = self.edges();
        let (x, y, u, v) = other.edges();
        l <= x && t <= y && r >= u && b >= v
    }
}

/// Compile once on subscription changes. Each tile belongs to a fixed set of
/// rectangles. A plan describes geometry only and cannot confer permission.
#[derive(Debug, Clone)]
pub struct RoiPlan {
    regions: Vec<Roi>,
    tiles: Vec<(Roi, u16)>,
    split: bool,
}
impl RoiPlan {
    /// Plan up to 16 caller-supplied rectangles. This only partitions
    /// geometry and never authorizes access to the resulting tiles.
    pub fn new(regions: &[Roi]) -> Option<Self> {
        if regions.is_empty() || regions.len() > 16 {
            return None;
        }
        let mut xs = Vec::new();
        let mut ys = Vec::new();
        for r in regions {
            let (x, y, u, v) = r.edges();
            xs.extend([x, u]);
            ys.extend([y, v]);
        }
        xs.sort_unstable();
        xs.dedup();
        ys.sort_unstable();
        ys.dedup();
        let mut tiles: Vec<(Roi, u16)> = Vec::new();
        for band in ys.windows(2) {
            let (y, b) = (band[0], band[1]);
            let mut runs: Vec<(i64, i64, u16)> = Vec::new();
            for pair in xs.windows(2) {
                let (x, r) = (pair[0], pair[1]);
                let mut mask = 0u16;
                for (i, region) in regions.iter().enumerate() {
                    let (l, t, u, v) = region.edges();
                    if x >= l && x < u && y >= t && y < v {
                        mask |= 1 << i;
                    }
                }
                if mask == 0 {
                    continue;
                }
                if let Some(last) = runs.last_mut()
                    && last.1 == x
                    && last.2 == mask
                {
                    last.1 = r;
                } else {
                    runs.push((x, r, mask));
                }
            }
            for (x, r, mask) in runs {
                if let Some((prev, _)) = tiles.iter_mut().find(|(rect, m)| {
                    let (l, _, u, v) = rect.edges();
                    *m == mask && l == x && u == r && v == y
                }) {
                    prev.h = prev.h.checked_add((b - y) as u32)?;
                } else {
                    tiles.push((
                        Roi::new(x as i32, y as i32, (r - x) as u32, (b - y) as u32)?,
                        mask,
                    ));
                }
            }
        }
        // The per-frame cache holds 16 entries. Preserve exact scopes on overflow.
        let split = tiles.len() <= 16 && tiles.iter().any(|(_, mask)| mask.count_ones() > 1);
        if !split {
            tiles = regions
                .iter()
                .enumerate()
                .map(|(i, &r)| (r, 1 << i))
                .collect();
        }
        Some(Self {
            regions: regions.to_vec(),
            tiles,
            split,
        })
    }
    pub fn split(&self) -> bool {
        self.split
    }
    pub fn inventory(&self) -> Vec<Roi> {
        self.tiles.iter().map(|(r, _)| *r).collect()
    }
    pub fn parts(&self, region: Roi) -> Option<impl Iterator<Item = Roi> + '_> {
        let i = self.regions.iter().position(|r| *r == region)?;
        Some(
            self.tiles
                .iter()
                .filter(move |(_, mask)| mask & (1 << i) != 0)
                .map(|(r, _)| *r),
        )
    }
}
