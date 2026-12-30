use super::{Crops, Pixels, Roi};
use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc::{SyncSender, sync_channel},
    },
    thread,
};

const MAX_PAGES: usize = 64;
const MAX_PAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_TOTAL_BYTES: usize = 128 * 1024 * 1024;

fn page_size(region: Roi) -> Option<usize> {
    let (w, h) = region.dimensions();
    (w as usize).checked_mul(h as usize)?.checked_mul(4)
        .filter(|&n| n <= MAX_PAGE_BYTES)
}

enum Job {
    Fill(usize),
    Dispose(Crops),
}
#[derive(Default)]
struct Ready {
    pages: Mutex<Vec<(usize, Pixels)>>,
    retiring: AtomicUsize,
    failures: AtomicUsize,
    // Refills the bounded queue refused. Retried on the next kernel call.
    owed: Mutex<Vec<usize>>,
    owed_len: AtomicUsize,
}
/// All pages are pristine. Never recycle a mapping after handing it to a reader.
pub struct RoiReserve {
    state: Arc<Ready>,
    queue: SyncSender<Job>,
    hits: AtomicUsize,
}
impl RoiReserve {
    /// Best-effort startup hints. An oversized feed must not prevent
    /// smaller exact crops from using the remaining inventory.
    pub fn from_hints(regions: impl IntoIterator<Item = Roi>) -> io::Result<Option<Arc<Self>>> {
        let mut budget = MAX_TOTAL_BYTES;
        let selected: Vec<_> = regions.into_iter().filter(|&region| {
            let Some(remaining) = page_size(region).and_then(|n| budget.checked_sub(n)) else {
                return false;
            };
            budget = remaining;
            true
        }).take(MAX_PAGES).collect();
        if selected.is_empty() {
            return Ok(None);
        }
        Self::start(&selected).map(Some)
    }

    /// One inventory item per requested rectangle, including repeated sizes.
    pub fn start(regions: &[Roi]) -> io::Result<Arc<Self>> {
        if regions.is_empty() || regions.len() > MAX_PAGES {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut budget = MAX_TOTAL_BYTES;
        let mut sizes = Vec::new();
        for region in regions {
            let len = page_size(*region).ok_or(io::ErrorKind::InvalidInput)?;
            budget = budget
                .checked_sub(len)
                .ok_or(io::ErrorKind::QuotaExceeded)?;
            sizes.push(len);
        }
        let (queue, rx) = sync_channel(sizes.len() + 2);
        let state = Arc::new(Ready::default());
        let worker = state.clone();
        thread::Builder::new()
            .name("roi-reserve".into())
            .spawn(move || {
                for job in rx {
                    match job {
                        Job::Fill(len) => {
                            match Pixels::new(len) {
                                Ok(mut pixels) => {
                                    // Materialize pages on this thread before publishing them.
                                    for byte in pixels.write().iter_mut().step_by(4096) {
                                        // SAFETY: unique, mapped byte. Prevent eliding first touch.
                                        unsafe { std::ptr::write_volatile(byte, 0) }
                                    }
                                    worker.pages.lock().unwrap().push((len, pixels));
                                }
                                Err(_) => {
                                    worker.failures.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                        Job::Dispose(old) => {
                            drop(old);
                            worker.retiring.fetch_sub(1, Ordering::Release);
                        }
                    }
                }
            })?;
        for n in sizes {
            queue
                .try_send(Job::Fill(n))
                .map_err(|_| io::ErrorKind::BrokenPipe)?;
        }
        Ok(Arc::new(Self {
            state,
            queue,
            hits: AtomicUsize::new(0),
        }))
    }
    pub fn ready(&self) -> usize {
        self.state.pages.lock().unwrap().len()
    }
    /// Worker allocation failures plus refills the bounded queue refused.
    pub fn failures(&self) -> usize {
        self.state.failures.load(Ordering::Relaxed)
    }
    pub fn hits(&self) -> usize {
        self.hits.load(Ordering::Relaxed)
    }
    pub(super) fn take(&self, len: usize) -> Option<Pixels> {
        let mut pages = self.state.pages.lock().unwrap();
        let i = pages.iter().position(|(size, _)| *size == len)?;
        let (_, pixels) = pages.swap_remove(i);
        drop(pages);
        self.hits.fetch_add(1, Ordering::Relaxed);
        // At most one outstanding fill per inventory item, plus two disposals.
        if self.state.owed_len.load(Ordering::SeqCst) > 0
            || self.queue.try_send(Job::Fill(len)).is_err()
        {
            let mut owed = self.state.owed.lock().unwrap();
            owed.push(len);
            self.flush(&mut owed);
        }
        Some(pixels)
    }
    /// A refused refill is counted and kept, so the inventory recovers on a later
    /// call instead of shrinking silently for the life of the pool.
    fn flush(&self, owed: &mut Vec<usize>) {
        owed.retain(|&len| {
            self.queue.try_send(Job::Fill(len)).is_err_and(|_| {
                self.state.failures.fetch_add(1, Ordering::Relaxed);
                true
            })
        });
        self.state.owed_len.store(owed.len(), Ordering::SeqCst);
    }
    pub(super) fn retire(&self, old: Crops) {
        if !old.entries.is_empty()
            && self
                .state
                .retiring
                .try_update(Ordering::AcqRel, Ordering::Relaxed, |n| {
                    (n < 2).then_some(n + 1)
                })
                .is_ok()
            && self.queue.try_send(Job::Dispose(old)).is_err()
        {
            self.state.retiring.fetch_sub(1, Ordering::Release);
        }
        if self.state.owed_len.load(Ordering::SeqCst) > 0 {
            let mut owed = self.state.owed.lock().unwrap();
            self.flush(&mut owed);
        }
    }
}

#[test]
fn oversize_hints_do_not_disable_the_next_small_crop() {
    let huge = Roi::new(0, 0, 8192, 8192).unwrap();
    let small = Roi::new(0, 0, 2, 3).unwrap();
    assert!(RoiReserve::from_hints([huge]).unwrap().is_none());
    assert!(RoiReserve::start(&[huge, small]).is_err());
    let pool = RoiReserve::from_hints([huge, small]).unwrap().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while pool.ready() == 0 {
        assert!(std::time::Instant::now() < deadline);
        thread::yield_now();
    }
    assert!(pool.take(24).is_some());
    assert_eq!(pool.hits(), 1);
}
