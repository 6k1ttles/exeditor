//! Cooperative disk scheduling. Visible reads preempt normal jobs in the
//! desktop controller. Either class blocks the cache writer at its next chunk.

use crate::jobs::JobControl;
use anyhow::Result;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Activity {
    foreground: usize,
    jobs: usize,
    resume: Option<Instant>,
}

/// All operations on the active document share one scheduler.
#[derive(Clone, Default)]
pub struct IoScheduler(Arc<Mutex<Activity>>);

/// A non-blocking priority claim. Always release on error or cancellation.
pub struct IoClaim {
    scheduler: IoScheduler,
    started: Instant,
    visible: bool,
}

impl IoScheduler {
    /// Claim the highest priority before spawning a page or cell reader.
    pub fn foreground(&self) -> IoClaim {
        self.claim(true)
    }

    /// Keep the cache quiescent for an interactive search, export or index.
    pub fn job(&self) -> IoClaim {
        self.claim(false)
    }

    fn claim(&self, visible: bool) -> IoClaim {
        let mut activity = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if visible {
            activity.foreground += 1;
        } else {
            activity.jobs += 1;
        }
        IoClaim {
            scheduler: self.clone(),
            started: Instant::now(),
            visible,
        }
    }

    /// Includes the post-scroll quiet interval so repeated seeks do not
    /// alternate with writes on a mechanical disk.
    pub fn busy(&self) -> bool {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        state.foreground != 0
            || state.jobs != 0
            || state.resume.is_some_and(|until| until > Instant::now())
    }

    pub(super) fn idle(&self, control: &JobControl, bytes: usize) -> Result<()> {
        control.checkpoint(bytes)?;
        while self.busy() {
            std::thread::sleep(Duration::from_millis(15));
            control.checkpoint(0)?;
        }
        Ok(())
    }
}

impl Drop for IoClaim {
    fn drop(&mut self) {
        let mut state = self.scheduler.0.lock().unwrap_or_else(|e| e.into_inner());
        if self.visible {
            state.foreground -= 1;
            let latency = self.started.elapsed();
            let delay = (latency * 5).clamp(Duration::from_millis(120), Duration::from_secs(2));
            let until = Instant::now() + delay;
            state.resume = Some(state.resume.map_or(until, |prev| prev.max(until)));
        } else {
            state.jobs -= 1;
        }
    }
}
