//! Optional non-blocking limits shared by model routes in this process.
//! A permit follows producer handles, independent of the Host's logical turn.
use super::{DispatchRequest, EventSink};
use std::{
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

/// Clone the same capacity into routes that share a physical resource.
/// A route may require more than one pool (e.g. model and accelerator).
/// There is no waiting queue. Saturation refuses a request immediately.
#[derive(Clone, Debug)]
pub struct ModelCapacity(Arc<Pool>);

#[derive(Debug)]
struct Pool {
    limit: NonZeroUsize,
    active: AtomicUsize,
    refused: AtomicUsize,
}

impl ModelCapacity {
    pub fn new(limit: NonZeroUsize) -> Self {
        Self(Arc::new(Pool {
            limit,
            active: AtomicUsize::new(0),
            refused: AtomicUsize::new(0),
        }))
    }

    pub fn limit(&self) -> NonZeroUsize {
        self.0.limit
    }

    /// Includes reservations made just before durable dispatch and any
    /// cancelled producers that still own a sender.
    pub fn active(&self) -> usize {
        self.0.active.load(Ordering::Acquire)
    }

    /// Number of failed attempts at this pool, excluding other refusal causes.
    pub fn refused(&self) -> usize {
        self.0.refused.load(Ordering::Relaxed)
    }

    fn acquire(&self) -> Result<Permit, String> {
        let limit = self.limit().get();
        if self
            .0
            .active
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < limit).then(|| n + 1)
            })
            .is_err()
        {
            self.0.refused.fetch_add(1, Ordering::Relaxed);
            return Err(format!(
                "model capacity exhausted: {limit} concurrent requests"
            ));
        }
        Ok(Permit {
            pool: self.0.clone(),
        })
    }
}

struct Permit {
    pool: Arc<Pool>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.pool.active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Cloning a producer shares its permits. A sender cloned by the caller
/// before dispatch never participates in their lifetime.
#[derive(Clone, Default)]
pub(super) struct Reservations(Vec<Arc<Permit>>);

impl DispatchRequest {
    /// Each router adds its own limits. Roll back this entire layer on
    /// refusal, even if the caller keeps the unsent request for a retry.
    pub(super) fn reserve(
        &mut self,
        capacities: &[ModelCapacity],
        next: impl FnOnce(&mut Self) -> Result<(), String>,
    ) -> Result<(), String> {
        let start = self.reservations.0.len();
        let result = self
            .reservations
            .extend(capacities)
            .and_then(|()| next(self));
        if result.is_err() {
            self.reservations.0.truncate(start);
        }
        result
    }
}

impl EventSink {
    pub(super) fn accept_reservations(
        &mut self,
        request: &mut DispatchRequest,
        capacities: &[ModelCapacity],
    ) -> Result<(), String> {
        if self.reservations.0.is_empty() {
            self.reservations = std::mem::take(&mut request.reservations);
        } else {
            self.reservations.0.append(&mut request.reservations.0);
        }
        self.reservations.extend(capacities)
    }
}

impl Reservations {
    fn extend(&mut self, capacities: &[ModelCapacity]) -> Result<(), String> {
        for cap in capacities {
            if !self
                .0
                .iter()
                .any(|permit| Arc::ptr_eq(&permit.pool, &cap.0))
            {
                self.0.push(Arc::new(cap.acquire()?));
            }
        }
        Ok(())
    }
}
