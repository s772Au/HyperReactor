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
}
/// All pages are pristine. Never recycle a mapping after handing it to a reader.
pub struct RoiReserve {
    state: Arc<Ready>,
    queue: SyncSender<Job>,
    hits: AtomicUsize,
}
impl RoiReserve {
    /// One inventory item per requested rectangle, including repeated sizes.
    pub fn start(regions: &[Roi]) -> io::Result<Arc<Self>> {
        if regions.is_empty() || regions.len() > 64 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut budget = 128usize * 1024 * 1024;
        let mut sizes = Vec::new();
        for region in regions {
            let (w, h) = region.dimensions();
            let len = (w as usize)
                .checked_mul(h as usize)
                .and_then(|n| n.checked_mul(4))
                .filter(|&n| n <= 64 * 1024 * 1024)
                .ok_or(io::ErrorKind::InvalidInput)?;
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
        let mut owed = self.state.owed.lock().unwrap();
        owed.push(len);
        self.flush(&mut owed);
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
        let mut owed = self.state.owed.lock().unwrap();
        self.flush(&mut owed);
    }
}
