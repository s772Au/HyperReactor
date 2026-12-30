//! One selected marker in a fixed scene. A discontinuity needs a new selection.
use hyperreactor_kernel::{
    Handle,
    frames::FramePool,
    media::frame::StoredFrame,
    roi::Roi,
    tracking::{Method, Policy, State, Tracker},
    vision::Icon,
};
use std::sync::Arc;

pub const STEP: u64 = 10_000;
pub const START: i32 = 24;
const W: u32 = 112;
const H: u32 = 16;
const Y: i32 = 8;
const COLOR: [u8; 4] = [97, 144, 228, 255];

fn region() -> Roi {
    Roi::new(0, 0, W, H).unwrap()
}

pub fn frame(sequence: u64, captured_us: u64, x: Option<i32>) -> StoredFrame {
    let mut pixels = vec![0; (W * H * 4) as usize];
    if let Some(x) = x {
        assert!((0..W as i32).contains(&x));
        let offset = 4 * (Y as usize * W as usize + x as usize);
        pixels[offset..offset + 4].copy_from_slice(&COLOR);
    }
    StoredFrame {
        id: sequence,
        width: W,
        height: H,
        pixels,
        encoded: false,
        captured_us,
        sequence,
        scene: 1,
        geometry: region(),
    }
}

pub struct Selection {
    pool: FramePool,
    bound: Option<(Handle, Tracker)>,
    sequence: u64,
}

impl Selection {
    pub fn new() -> Self {
        Self {
            pool: FramePool::new(region(), 3).unwrap(),
            bound: None,
            sequence: 0,
        }
    }

    pub fn observe(&mut self, owner: Handle, image: &StoredFrame, now: u64) -> Option<&Tracker> {
        // The sample source numbers frames from 1. Never renumber a dropped,
        // stale or foreign frame into a consecutive pair in the local pool.
        if image.scene != 1
            || image.geometry != region()
            || image.encoded
            || (image.width, image.height) != (W, H)
            || image.pixels.len() != (W * H * 4) as usize
            || image.sequence != self.sequence.checked_add(1)?
            || now.checked_sub(image.captured_us)? > STEP
        {
            return None;
        }
        self.pool
            .try_publish(image.captured_us, |dst| {
                dst.copy_from_slice(&image.pixels);
                Ok(())
            })
            .ok()??;
        self.sequence = image.sequence;
        let current = self.pool.latest()?;
        if self.sequence == 1 {
            let tracker = Tracker::start(
                owner,
                Arc::new(Icon::bgra(1, 1, COLOR.to_vec(), 0)?),
                region(),
                &current,
                (START, Y),
                Policy {
                    speed_px_s: 800,
                    max_gap_us: 4 * STEP,
                    max_age_us: 3 * STEP,
                    max_error_px: 8,
                },
                Method::LastPosition,
                None,
            )?;
            self.bound = Some((owner, tracker));
        }
        let (selected, tracker) = self.bound.as_mut()?;
        if *selected != owner || tracker.observe(&current) != State::Visible {
            return None;
        }
        Some(tracker)
    }
}
