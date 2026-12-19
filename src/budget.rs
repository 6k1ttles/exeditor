//! Shared admission control for the engine. Charge capacities before creating
//! readers, workers or buffers. The kernel's file cache is outside this budget.

use anyhow::{ensure, Result};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

pub(crate) const MIB: usize = 1024 * 1024;
/// Ordinary operations must fit in this pool, even during a build.
pub const BASE_BYTES: usize = 768 * MIB;
/// The independent heavy allowance cannot displace interactive work.
pub const PEAK_BYTES: usize = 1408 * MIB;

/// Clones share a single atomic ledger. The low word counts ordinary bytes,
/// the high word counts transient indexing and cache construction bytes.
#[derive(Clone, Debug, Default)]
pub struct Budget(Arc<AtomicU64>);

/// A reservation lasts for the whole lifetime of the buffers it covers.
#[derive(Debug)]
pub struct Reservation {
    ledger: Budget,
    charge: u64,
}

impl Budget {
    /// Total admitted bytes, including parked workers and in-flight blocks.
    pub fn used(&self) -> usize {
        let value = self.0.load(Ordering::Acquire);
        value as u32 as usize + (value >> 32) as usize
    }

    /// Remaining ordinary capacity. Advisory only, admission is still atomic.
    pub(crate) fn available(&self) -> usize {
        BASE_BYTES - self.0.load(Ordering::Acquire) as u32 as usize
    }

    /// Reject before allocation. Callers can reduce concurrency or bypass
    /// optional caches without waiting while holding a partial reservation.
    pub fn reserve(&self, bytes: usize) -> Result<Reservation> {
        self.admit(bytes, false)
    }

    pub(crate) fn heavy(&self, bytes: usize) -> Result<Reservation> {
        self.admit(bytes, true)
    }

    fn admit(&self, bytes: usize, heavy: bool) -> Result<Reservation> {
        let limit = if heavy {
            PEAK_BYTES - BASE_BYTES
        } else {
            BASE_BYTES
        };
        ensure!(bytes <= limit, "Запрос превышает бюджет памяти движка");
        let shift = if heavy { 32 } else { 0 };
        let charge = (bytes as u64) << shift;
        self.0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                let taken = (current >> shift) as u32 as usize;
                (taken <= limit - bytes).then(|| current + charge)
            })
            .map_err(|_| anyhow::anyhow!("Недостаточно свободной памяти в бюджете движка"))?;
        Ok(Reservation {
            ledger: self.clone(),
            charge,
        })
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.ledger.0.fetch_sub(self.charge, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    #[test]
    fn concurrent_guards_cannot_overbook_and_release_on_error() {
        let budget = Budget::default();
        let base = budget.reserve(BASE_BYTES - 1).unwrap();
        let heavy = budget.heavy(PEAK_BYTES - BASE_BYTES).unwrap();
        assert!(budget.heavy(1).is_err());
        let gate = Barrier::new(8);
        let mut successes = 0;
        std::thread::scope(|scope| {
            let workers = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        let ticket = budget.reserve(1);
                        gate.wait();
                        let at_peak = budget.used();
                        gate.wait();
                        assert!(at_peak <= PEAK_BYTES);
                        ticket.is_ok()
                    })
                })
                .collect::<Vec<_>>();
            for worker in workers {
                successes += usize::from(worker.join().unwrap());
            }
        });
        assert_eq!(successes, 1);
        drop((base, heavy));
        let failed = || -> Result<()> {
            let _reservation = budget.reserve(BASE_BYTES)?;
            anyhow::bail!("cancelled after admission")
        };
        assert!(failed().is_err());
        assert_eq!(budget.used(), 0);
    }
}
