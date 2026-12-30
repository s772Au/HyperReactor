//! Only the track entry pays for a second capture, decoding and ROI isolation.
use super::*;
use crate::{
    frames::{Frame, FramePool},
    tracking::{Method, Policy as TrackPolicy, Tracker},
    vision::Icon,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use zune_jpeg::{JpegDecoder, zune_core::bytestream::ZCursor};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pair {
    clip: (i32, i32, u32, u32),
    center: (i32, i32),
    previous: String,
    current: String,
    gap_us: u64,
    age_us: u64,
    method: Method,
}

fn publish(pool: &mut FramePool, jpeg: &str, bounds: Roi, at: u64) -> Option<Frame> {
    if jpeg.len() > 4_194_304 {
        return None;
    }
    let bytes = STANDARD.decode(jpeg).ok()?;
    let mut d = JpegDecoder::new(ZCursor::new(bytes));
    d.decode_headers().ok()?;
    let info = d.info()?;
    if (u32::from(info.width), u32::from(info.height)) != bounds.dimensions() {
        return None;
    }
    let pixels = d.decode().ok()?;
    pool.try_publish(at, |buf| {
        if pixels.len() != buf.len() / 4 * 3 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        for (b, rgb) in buf
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(pixels.as_chunks::<3>().0)
        {
            b.copy_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
        }
        Ok(())
    })
    .ok()??;
    pool.latest()
}

pub(super) struct Selection {
    pub(super) tracker: Tracker,
    pub(super) pool: FramePool,
    pub(super) region: Roi,
}
impl Pair {
    pub(super) fn select(
        self,
        owner: Handle,
        now: u64,
        reserve: Option<std::sync::Arc<crate::frames::RoiReserve>>,
    ) -> Option<Selection> {
        let (x, y, w, h) = self.clip;
        if w > 1280
            || h > 1080
            || x < 0
            || y < 0
            || self.age_us > 400_000
            || self.gap_us > 30_000_000
        {
            return None;
        }
        let bounds = Roi::new(x, y, w, h)?;
        let mut pool = FramePool::new(bounds, 2).ok()?;
        pool.set_reserve(reserve);
        let current_at = now.checked_sub(self.age_us)?;
        let first = publish(
            &mut pool,
            &self.previous,
            bounds,
            current_at.checked_sub(self.gap_us)?,
        )?;
        let (cx, cy) = self.center;
        let patch = Roi::new(cx.checked_sub(12)?, cy.checked_sub(12)?, 25, 25)?;
        let pixels = first.rows(patch)?.flatten().copied().collect();
        let icon = std::sync::Arc::new(Icon::bgra(25, 25, pixels, 18)?);
        // The bounds' exclusive right/bottom edge may sit at i32::MAX + 1
        // (e.g. x + w - 1 == i32::MAX), so compute edges in i64 like Roi.
        let left = i64::from(cx).saturating_sub(192).max(i64::from(x));
        let top = i64::from(cy).saturating_sub(192).max(i64::from(y));
        let right = (i64::from(cx) + 193).min(i64::from(x) + i64::from(w));
        let bottom = (i64::from(cy) + 193).min(i64::from(y) + i64::from(h));
        let region = Roi::new(
            left as i32,
            top as i32,
            (right - left) as u32,
            (bottom - top) as u32,
        )?;
        let tracker = Tracker::start(
            owner,
            icon,
            region,
            &first,
            self.center,
            TrackPolicy {
                speed_px_s: 1200,
                max_gap_us: 30_000_000,
                max_age_us: 400_000,
                max_error_px: 192,
            },
            self.method,
            None,
        )?;
        publish(&mut pool, &self.current, bounds, current_at)?;
        Some(Selection {
            tracker,
            pool,
            region,
        })
    }
}
