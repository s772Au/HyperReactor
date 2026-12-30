//! Single producer, immutable BGRA snapshots. Only the host owns the pool.
use crate::{Kernel, Rights, Turn, roi::Roi};
mod reserve;
#[cfg(windows)]
mod program_roi;
#[cfg(windows)]
pub(crate) use program_roi::ProgramMappings;
pub use reserve::RoiReserve;
use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

/// Byte quota of one frame's ROI cache. The entry count stays capped separately.
const ROI_CACHE_BYTES: usize = 64 * 1024 * 1024;

struct Slot {
    pixels: Pixels,
    retired: AtomicBool,
    // Only reusable capture slots have a cache. Detached views are never recycled.
    crops: Option<Mutex<Crops>>,
}
#[derive(Default)]
struct Crops {
    sequence: u64,
    bytes: usize,
    entries: Vec<(Roi, Arc<Mutex<Option<Frame>>>)>,
}
impl Slot {
    fn new(len: usize) -> io::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            pixels: Pixels::new(len)?,
            retired: AtomicBool::new(false),
            crops: Some(Mutex::default()),
        }))
    }
}
#[derive(Clone)]
pub struct Frame {
    pub(crate) pool_id: u64,
    slot: Arc<Slot>,
    reserve: Option<Arc<RoiReserve>>,
    bounds: Roi,
    sequence: u64,
    captured_us: u64,
}
impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Frame")
            .field("sequence", &self.sequence)
            .field("bounds", &self.bounds)
            .finish_non_exhaustive()
    }
}
impl Frame {
    /// Host-side preparation. Cache one immutable mapping per frame and exact ROI.
    /// Slow allocation and copy happen outside the index lock and capture path.
    pub fn isolated_roi(&self, region: Roi) -> io::Result<Self> {
        let rows = self.rows(region).ok_or(io::ErrorKind::InvalidInput)?;
        let Some(index) = &self.slot.crops else {
            if self.bounds == region {
                return Ok(self.clone());
            }
            // A reader that already resolved a wider ROI can pass an
            // attenuated sub-ROI on (W7.5). Only shrinking is possible: rows
            // checks the new rectangle against this frame's bounds.
            let (w, h) = region.dimensions();
            let stride = w as usize * 4;
            let len = stride * h as usize;
            let mut pixels = Pixels::new(len)?;
            for (dst, src) in pixels.write().chunks_exact_mut(stride).zip(rows) {
                dst.copy_from_slice(src);
            }
            return Ok(Self {
                reserve: None,
                slot: Arc::new(Slot {
                    pixels,
                    retired: AtomicBool::new(false),
                    crops: None,
                }),
                bounds: region,
                ..self.clone()
            });
        };
        let (w, h) = region.dimensions();
        // rows already checked that the rectangle fits this addressable frame.
        let stride = w as usize * 4;
        let len = stride * h as usize;
        let entry = {
            let mut cache = index
                .lock()
                .map_err(|_| io::Error::other("ROI index poisoned"))?;
            if cache.sequence != self.sequence {
                // Arc::get_mut prevents reusing the source while a reader is copying.
                if let Some(pool) = &self.reserve {
                    pool.retire(std::mem::take(&mut *cache));
                } else {
                    cache.entries.clear();
                }
                cache.sequence = self.sequence;
                cache.bytes = 0;
            }
            if let Some((_, hit)) = cache.entries.iter().find(|(key, _)| *key == region) {
                hit.clone()
            } else {
                if cache.entries.len() >= 16
                    || cache
                        .bytes
                        .checked_add(len)
                        .is_none_or(|total| total > ROI_CACHE_BYTES)
                {
                    return Err(io::ErrorKind::QuotaExceeded.into());
                }
                let cell = Arc::new(Mutex::new(None));
                cache.entries.push((region, cell.clone()));
                cache.bytes += len;
                cell
            }
        };
        let mut cached = entry
            .lock()
            .map_err(|_| io::Error::other("ROI copy poisoned"))?;
        if let Some(hit) = cached.as_ref() {
            return Ok(hit.clone());
        }
        let mut pixels = match self.reserve.as_ref().and_then(|pool| pool.take(len)) {
            Some(pixels) => pixels,
            None => Pixels::new(len)?,
        };
        for (dst, src) in pixels.write().chunks_exact_mut(stride).zip(rows) {
            dst.copy_from_slice(src);
        }
        let result = Self {
            pool_id: self.pool_id,
            reserve: None,
            slot: Arc::new(Slot {
                pixels,
                retired: AtomicBool::new(false),
                crops: None,
            }),
            bounds: region,
            sequence: self.sequence,
            captured_us: self.captured_us,
        };
        *cached = Some(result.clone());
        Ok(result)
    }
    /// Input is a single pool frame or one validated, disjoint partition
    /// retained from the previous hop. Only reassemble when a new crop
    /// straddles a tile boundary.
    #[cfg(windows)]
    fn from_parts(parts: &[Frame], bounds: Roi) -> io::Result<Self> {
        if let Some(frame) = parts.iter().find(|f| f.bounds.contains(bounds)) {
            return frame.isolated_roi(bounds);
        }
        let invalid = io::ErrorKind::InvalidInput;
        let first = parts.first().ok_or(invalid)?;
        let (x, y) = bounds.desktop(0, 0).ok_or(invalid)?;
        let (w, h) = bounds.dimensions();
        let stride = (w as usize).checked_mul(4).ok_or(invalid)?;
        let len = stride.checked_mul(h as usize).ok_or(invalid)?;
        let mut pixels = Pixels::new(len)?;
        let mut written = 0usize;
        for tile in parts {
            let Some(area) = bounds.intersection(tile.bounds) else { continue };
            let (left, top) = area.desktop(0, 0).ok_or(invalid)?;
            let mut offset = top.abs_diff(y) as usize * stride + left.abs_diff(x) as usize * 4;
            for row in tile.rows(area).ok_or(invalid)? {
                pixels.write().get_mut(offset..offset + row.len()).ok_or(invalid)?
                    .copy_from_slice(row);
                written += row.len();
                offset += stride;
            }
        }
        if written != len {
            return Err(invalid.into());
        }
        Ok(Self {
            bounds,
            reserve: None,
            slot: Arc::new(Slot { pixels, retired: AtomicBool::new(false), crops: None }),
            ..first.clone()
        })
    }

    pub fn sequence(&self) -> u64 {
        self.sequence
    }
    pub fn captured_us(&self) -> u64 {
        self.captured_us
    }
    pub fn bounds(&self) -> Roi {
        self.bounds
    }
    pub fn bytes(&self) -> &[u8] {
        self.slot.pixels.read()
    }
    pub fn rows(&self, region: Roi) -> Option<impl Iterator<Item = &[u8]>> {
        region.rows(
            self.bounds,
            self.bytes(),
            self.bounds.dimensions().0 as usize * 4,
        )
    }
}
pub struct FramePool {
    id: u64,
    slots: Vec<Arc<Slot>>,
    reserve: Option<Arc<RoiReserve>>,
    bounds: Roi,
    len: usize,
    current: Option<usize>,
    sequence: u64,
    captured_us: u64,
    dropped: u64,
}
impl FramePool {
    /// Applies to subsequent snapshots. A missing or empty reserve falls back
    /// to creating a fresh isolated mapping, never the parent frame.
    pub fn set_reserve(&mut self, reserve: Option<Arc<RoiReserve>>) {
        self.reserve = reserve;
    }
    pub fn new(bounds: Roi, count: usize) -> io::Result<Self> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let (w, h) = bounds.dimensions();
        let len = (w as usize)
            .checked_mul(h as usize)
            .and_then(|n| n.checked_mul(4))
            .filter(|&n| n <= isize::MAX as usize && count >= 2)
            .ok_or(io::ErrorKind::InvalidInput)?;
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(count)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        for _ in 0..count {
            slots.push(Slot::new(len)?);
        }
        Ok(Self {
            id: NEXT
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_add(1))
                .map_err(|_| io::Error::other("frame pool id overflow"))?,
            slots,
            reserve: None,
            bounds,
            len,
            current: None,
            sequence: 0,
            captured_us: 0,
            dropped: 0,
        })
    }
    pub fn dropped(&self) -> u64 {
        self.dropped
    }
    /// Copy a decoded RGBA8 timeline frame into a BGRA slot in one pass.
    /// Exact geometry is required. The capture timestamp is preserved and
    /// the returned sequence is local to this pool. Callers must check the
    /// source scene, sequence and freshness before extending a track.
    pub fn try_publish_rgba(
        &mut self,
        frame: &crate::media::frame::StoredFrame,
    ) -> io::Result<Option<u64>> {
        if frame.encoded
            || frame.geometry != self.bounds
            || (frame.width, frame.height) != self.bounds.dimensions()
            || frame.pixels.len() != self.len
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.try_publish(frame.captured_us, |dst| {
            for (out, &[r, g, b, a]) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(frame.pixels.as_chunks::<4>().0)
            {
                *out = [b, g, r, a];
            }
            Ok(())
        })
    }

    /// Fill every byte before returning Ok. A failed fill never changes latest.
    /// None means no spare slot. No callbacks, waits or allocations on saturation.
    /// An abandoned mapping is replaced with a fresh one, never recycled.
    pub fn try_publish(
        &mut self,
        captured_us: u64,
        fill: impl FnOnce(&mut [u8]) -> io::Result<()>,
    ) -> io::Result<Option<u64>> {
        let count = self.slots.len();
        let first = self.current.map_or(0, |i| i + 1);
        for offset in 0..count - usize::from(self.current.is_some()) {
            let i = (first + offset) % count;
            if Arc::get_mut(&mut self.slots[i]).is_some_and(|s| *s.retired.get_mut()) {
                // A lost acknowledgement abandoned this mapping. Maintenance keeps the
                // capacity: only the idle slot is replaced, latest is untouched.
                match Slot::new(self.len) {
                    Ok(fresh) => self.slots[i] = fresh,
                    Err(_) => continue,
                }
            }
            let Some(slot) = Arc::get_mut(&mut self.slots[i]) else {
                continue;
            };
            let next = self
                .sequence
                .checked_add(1)
                .ok_or(io::ErrorKind::InvalidData)?;
            fill(slot.pixels.write())?;
            self.current = Some(i);
            self.sequence = next;
            self.captured_us = captured_us;
            return Ok(Some(next));
        }
        self.dropped = self.dropped.saturating_add(1);
        Ok(None)
    }
    pub fn latest(&self) -> Option<Frame> {
        Some(Frame {
            pool_id: self.id,
            slot: self.slots[self.current?].clone(),
            reserve: self.reserve.clone(),
            bounds: self.bounds,
            sequence: self.sequence,
            captured_us: self.captured_us,
        })
    }
    /// Maintenance only. Never recycle an abandoned mapping. Preserve latest.
    pub fn replace_retired(&mut self) -> io::Result<usize> {
        let mut replaced = 0;
        for (i, s) in self.slots.iter_mut().enumerate() {
            if Some(i) != self.current && s.retired.load(Ordering::Acquire) {
                *s = Slot::new(self.len)?;
                replaced += 1;
            }
        }
        Ok(replaced)
    }
}
/// A single feed must cover the entire request. Adjacent rectangles do
/// not authorize a bounding box. Legacy triggers have no capture contract.
pub(crate) fn covers(feeds: &[crate::contract::config::FeedSpec], region: Roi) -> bool {
    feeds.is_empty() || feeds.iter().any(|feed| feed.roi.is_none_or(|b| {
        Roi::new(b.x, b.y, b.w, b.h).is_some_and(|limit| limit.contains(region))
    }))
}

impl Kernel {
    pub fn view_latest(&self, t: &Turn, pool: &FramePool) -> Option<Frame> {
        if !self.can_execute(t) || !self.permits(t.source(), Rights::VIEW) {
            return None;
        }
        let frame = pool.latest()?;
        let feeds = t.config().map_or(&[][..], |c| c.capture.feeds.as_slice());
        if covers(feeds, frame.bounds()) {
            return Some(frame);
        }
        let [feed] = feeds else { return None };
        let b = feed.roi?;
        frame.isolated_roi(Roi::new(b.x, b.y, b.w, b.h)?).ok()
    }
}

#[cfg(not(windows))]
struct Pixels(Box<[u8]>);
#[cfg(not(windows))]
impl Pixels {
    fn new(len: usize) -> io::Result<Self> {
        let mut v = Vec::new();
        v.try_reserve_exact(len)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        v.resize(len, 0);
        Ok(Self(v.into_boxed_slice()))
    }
    fn read(&self) -> &[u8] {
        &self.0
    }
    fn write(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

#[cfg(windows)]
use win::Pixels;
#[cfg(windows)]
pub use win::RemoteFrame;
#[cfg(windows)]
mod win {
    use super::*;
    use crate::isolation::IsolatedWorker;
    use std::{
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        ptr::{NonNull, null, null_mut},
        sync::atomic::AtomicU64,
    };
    use windows_sys::Win32::{
        Foundation::*,
        System::{Memory::*, Threading::GetCurrentProcess},
    };
    pub(super) struct Pixels {
        handle: OwnedHandle,
        ptr: NonNull<u8>,
        len: usize,
    }
    // Stable, owned view. Host writes require exclusive slot ownership.
    // Remote handles only grant read access and cannot mutate the backing store.
    unsafe impl Send for Pixels {}
    unsafe impl Sync for Pixels {}
    impl Pixels {
        pub(super) fn new(len: usize) -> io::Result<Self> {
            // Anonymous pagefile mapping, initially zeroed, positive checked length.
            unsafe {
                let raw = CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    null(),
                    PAGE_READWRITE,
                    ((len as u64) >> 32) as u32,
                    len as u32,
                    null(),
                );
                if raw.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let handle = OwnedHandle::from_raw_handle(raw);
                let view = MapViewOfFile(raw, FILE_MAP_WRITE | FILE_MAP_READ, 0, 0, len);
                let ptr = NonNull::new(view.Value.cast()).ok_or_else(io::Error::last_os_error)?;
                Ok(Self { handle, ptr, len })
            }
        }
        pub(super) fn read(&self) -> &[u8] {
            // The view stays mapped for the borrow, no mutable alias while pinned.
            unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
        }
        pub(super) fn write(&mut self) -> &mut [u8] {
            // Only accessible through Arc::get_mut on an idle, non-retired slot.
            unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
        }
    }
    impl Drop for Pixels {
        fn drop(&mut self) {
            unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.ptr.as_ptr().cast(),
                });
            }
        }
    }
    /// Trusted protocol. Worker must unmap and close before acknowledging.
    #[must_use]
    pub struct RemoteFrame {
        frame: Frame,
        ticket: u64,
        remote: usize,
        binding: (u64, u64),
        released: bool,
    }
    impl RemoteFrame {
        pub fn ticket(&self) -> u64 {
            self.ticket
        }
        /// Valid only in the target process.
        pub fn remote_handle(&self) -> usize {
            self.remote
        }
        pub fn frame(&self) -> &Frame {
            &self.frame
        }
        pub fn acknowledge(mut self, worker: &IsolatedWorker, ticket: u64) -> bool {
            self.released = self.ticket == ticket && worker.matches(self.binding.0, self.binding.1);
            self.released
        }
    }
    impl Drop for RemoteFrame {
        fn drop(&mut self) {
            if !self.released {
                self.frame.slot.retired.store(true, Ordering::Release);
            }
        }
    }
    impl Kernel {
        /// Only transfer the tightly packed, single-use mapping to the recipient.
        pub fn grant_received_tile(
            &self,
            t: &Turn,
            worker: &IsolatedWorker,
            index: usize,
        ) -> io::Result<RemoteFrame> {
            let id = t
                .target()
                .program_id()
                .ok_or(io::ErrorKind::PermissionDenied)?;
            if !worker.matches(self.id, id) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let tile = self
                .authorized_tile(t, index)
                .ok_or(io::ErrorKind::PermissionDenied)?;
            self.duplicate_frame(worker, id, tile)
        }
        /// Prepare every tile before duplicating the first handle. Keep the
        /// original restricted resource on the turn for one attenuated relay.
        pub(crate) fn grant_managed_roi(
            &mut self,
            turn: &mut Turn,
            worker: &IsolatedWorker,
            reserve: Option<&RoiReserve>,
            plan: Option<&crate::roi::RoiPlan>,
            grants: &mut Vec<RemoteFrame>,
            now: u64,
            scene_generation: Option<u64>,
        ) -> io::Result<()> {
            let denied = io::ErrorKind::PermissionDenied;
            // Managed workers do not pass through the in-process ProgramCtx
            // handler; the kernel must enforce the same evidence gate before
            // any ROI is mapped or duplicated. An old-scene or expired frame
            // capability is refused even if a scene change happened while the
            // call was queued. `None` (non-host callers) still checks its own
            // issuance fields and absolute deadline.
            if !self.frame_argument_live(turn, now, scene_generation) {
                return Err(denied.into());
            }
            let id = turn.target().program_id().ok_or(denied)?;
            if !worker.matches(self.id, id) || !self.can_execute(turn) {
                return Err(denied.into());
            }
            let program = self.program_frame(turn, now);
            let pool = turn.pool_argument();
            let region = match (&program, pool) {
                (Some((_, Some(region))), None) => *region,
                (None, Some((_, region))) => region,
                _ => return Err(denied.into()),
            };
            let parts: Vec<_> = plan.and_then(|p| p.parts(region))
                .map(|parts| parts.collect()).unwrap_or_else(|| vec![region]);
            if parts.is_empty() || parts.iter().any(|&part| !region.contains(part)) {
                return Err(denied.into());
            }
            let mut frames = Vec::with_capacity(parts.len());
            for part in parts {
                frames.push(match &program {
                    Some((source, _)) => self.program_mappings.get(source, part, reserve)?,
                    None => Frame::from_parts(pool.ok_or(denied)?.0, part)?,
                });
            }
            for frame in &frames {
                if !self.can_execute(turn) {
                    return Err(denied.into());
                }
                grants.push(self.duplicate_frame(worker, id, frame)?);
            }
            if program.is_none() {
                // Never hold a capture slot across worker I/O or a relay.
                turn.detach_pool_argument(frames);
            }
            Ok(())
        }

        pub fn grant_received_roi(
            &self,
            t: &mut Turn,
            worker: &IsolatedWorker,
        ) -> io::Result<RemoteFrame> {
            let id = t
                .target()
                .program_id()
                .ok_or(io::ErrorKind::PermissionDenied)?;
            if !worker.matches(self.id, id) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let isolated = self.received_roi(t)?;
            self.duplicate_frame(worker, id, &isolated)
        }
        pub fn grant_frame(
            &self,
            t: &Turn,
            worker: &IsolatedWorker,
            frame: &Frame,
        ) -> io::Result<RemoteFrame> {
            let id = t
                .target()
                .program_id()
                .ok_or(io::ErrorKind::PermissionDenied)?;
            if !worker.matches(self.id, id)
                || !self.can_execute(t)
                || !((self.permits(t.source(), Rights::VIEW)
                    && t.config().is_none_or(|c| covers(&c.capture.feeds, frame.bounds())))
                    || self
                        .received_frame(t)
                        .is_some_and(|f| Arc::ptr_eq(&f.slot, &frame.slot)))
            {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            if worker.is_container() && frame.slot.crops.is_some() {
                return self.duplicate_frame(worker, id, &frame.isolated_roi(frame.bounds)?);
            }
            self.duplicate_frame(worker, id, frame)
        }
        fn duplicate_frame(
            &self,
            worker: &IsolatedWorker,
            id: u64,
            frame: &Frame,
        ) -> io::Result<RemoteFrame> {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let ticket = NEXT
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
                .map_err(|_| io::ErrorKind::InvalidData)?;
            let mut out = null_mut();
            // Both local handles remain owned for this call. The child owns out.
            if unsafe {
                DuplicateHandle(
                    GetCurrentProcess(),
                    frame.slot.pixels.handle.as_raw_handle(),
                    worker.process.as_raw_handle(),
                    &mut out,
                    FILE_MAP_READ,
                    0,
                    0,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(RemoteFrame {
                frame: frame.clone(),
                ticket,
                remote: out as usize,
                binding: (self.id, id),
                released: false,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoded_timeline_pixels_enter_the_pool_as_bgra_without_relabeling_the_capture() {
        let bounds = Roi::new(-2, 3, 2, 1).unwrap();
        let mut pool = FramePool::new(bounds, 2).unwrap();
        let mut src = crate::media::frame::StoredFrame {
            id: 12,
            sequence: 41,
            scene: 2,
            captured_us: 700,
            width: 2,
            height: 1,
            geometry: bounds,
            encoded: false,
            pixels: vec![11, 22, 33, 44, 55, 66, 77, 88],
        };
        assert_eq!(pool.try_publish_rgba(&src).unwrap(), Some(1));
        let retained = pool.latest().unwrap();
        assert_eq!(retained.bytes(), &[33, 22, 11, 44, 77, 66, 55, 88]);
        assert_eq!(src.pixels, [11, 22, 33, 44, 55, 66, 77, 88]);
        assert_eq!(retained.captured_us(), 700);
        assert_eq!(retained.bounds(), bounds);

        src.captured_us = 800;
        use crate::media::frame::StoredFrame;
        for invalid in [
            StoredFrame { encoded: true, ..src.clone() },
            StoredFrame { geometry: Roi::new(0, 3, 2, 1).unwrap(), ..src.clone() },
            StoredFrame { width: 1, height: 2, ..src.clone() },
            StoredFrame { pixels: vec![0; 7], ..src.clone() },
            StoredFrame { pixels: vec![0; 9], ..src.clone() },
        ] {
            let err = pool.try_publish_rgba(&invalid).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
        assert_eq!(pool.latest().unwrap().captured_us(), 700);
        assert_eq!(pool.dropped(), 0);
        src.pixels[0] = 99;
        assert_eq!(pool.try_publish_rgba(&src).unwrap(), Some(2));
        assert_eq!(pool.latest().unwrap().bytes()[2], 99);
        assert_eq!(retained.bytes()[2], 11);
        assert_eq!(pool.try_publish_rgba(&src).unwrap(), None);
        assert_eq!(pool.dropped(), 1);
        drop(retained);
        assert_eq!(pool.try_publish_rgba(&src).unwrap(), Some(3));
    }

    #[cfg(windows)]
    #[test]
    fn detached_tiles_reassemble_only_the_requested_pixels() {
        let region = Roi::new(-2, 0, 4, 2).unwrap();
        let mut pool = FramePool::new(region, 2).unwrap();
        pool.try_publish(8, |pixels| {
            for (i, byte) in pixels.iter_mut().enumerate() { *byte = i as u8; }
            Ok(())
        }).unwrap();
        let source = pool.latest().unwrap();
        let parts = [-2, 0].map(|x| source.isolated_roi(Roi::new(x, 0, 2, 2).unwrap()).unwrap());
        drop(source);
        let middle = Roi::new(-1, 0, 2, 2).unwrap();
        let frame = Frame::from_parts(&parts, middle).unwrap();
        assert_eq!(frame.bytes(), &[4,5,6,7,8,9,10,11,20,21,22,23,24,25,26,27]);
        assert_eq!(frame.bounds(), middle);
        assert_eq!(frame.captured_us(), 8);
        assert!(Frame::from_parts(&parts[..1], middle).is_err());
        assert!(Frame::from_parts(&parts, Roi::new(-3,0,3,2).unwrap()).is_err());
    }

    /// An unacknowledged grant retires its slot. The next capture must reclaim the
    /// capacity with a fresh mapping instead of shrinking the pool for good.
    #[test]
    fn lost_acknowledgement_slot_is_replaced_by_the_next_capture() {
        fn publish(pool: &mut FramePool, n: u8) -> io::Result<Option<u64>> {
            pool.try_publish(n as u64, |b| {
                b.fill(n);
                Ok(())
            })
        }
        let mut pool = FramePool::new(Roi::new(0, 0, 2, 2).unwrap(), 2).unwrap();
        assert_eq!(publish(&mut pool, 1).unwrap(), Some(1));
        assert_eq!(publish(&mut pool, 2).unwrap(), Some(2));
        // RemoteFrame::drop marks the slot of a frame that was never acknowledged.
        pool.slots[0].retired.store(true, Ordering::Release);
        assert_eq!(publish(&mut pool, 3).unwrap(), Some(3));
        assert_eq!(pool.dropped(), 0);
        assert_eq!(pool.latest().unwrap().bytes(), &[3; 16]);
        // Losing the other slot as well must not empty the pool.
        pool.slots[1].retired.store(true, Ordering::Release);
        assert_eq!(publish(&mut pool, 4).unwrap(), Some(4));
        assert_eq!(pool.dropped(), 0);
        assert_eq!(pool.latest().unwrap().bytes(), &[4; 16]);
    }
}
