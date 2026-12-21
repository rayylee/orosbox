use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resources {
    pub cpu_millicores: u32,
    pub memory_mb: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AdmissionError {
    CpuExhausted,
    MemoryExhausted,
    SandboxLimit,
    CreateConcurrency,
}

impl fmt::Display for AdmissionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AdmissionError::CpuExhausted => write!(f, "node CPU quota exhausted"),
            AdmissionError::MemoryExhausted => write!(f, "node memory quota exhausted"),
            AdmissionError::SandboxLimit => write!(f, "node sandbox limit reached"),
            AdmissionError::CreateConcurrency => write!(f, "node create concurrency limit reached"),
        }
    }
}

#[derive(Debug, Default)]
struct UsedState {
    cpu_millicores: u64,
    memory_mb: u64,
    sandboxes: u32,
}

#[derive(Debug)]
pub struct AdmissionController {
    capacity: Resources,
    max_sandboxes: u32,
    max_concurrent_creates: u32,
    starting: Arc<Semaphore>,
    used: Mutex<UsedState>,
    in_flight_creates: AtomicU64,
}

#[derive(Debug)]
pub struct Reservation {
    controller: Arc<AdmissionController>,
    resources: Resources,
    permit: Option<OwnedSemaphorePermit>,
}

impl Reservation {
    /// Release the create-concurrency slot after the runtime create ends. The
    /// resource accounting stays held for the sandbox's lifetime.
    pub fn finish_create(&mut self) {
        if self.permit.take().is_some() {
            self.controller
                .in_flight_creates
                .fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl AdmissionController {
    pub fn new(capacity: Resources, max_sandboxes: u32, max_concurrent_creates: u32) -> Self {
        Self {
            capacity,
            max_sandboxes,
            max_concurrent_creates,
            starting: Arc::new(Semaphore::new(max_concurrent_creates.max(1) as usize)),
            used: Mutex::new(UsedState::default()),
            in_flight_creates: AtomicU64::new(0),
        }
    }

    pub fn capacity(&self) -> Resources {
        self.capacity
    }

    pub fn max_sandboxes(&self) -> u32 {
        self.max_sandboxes
    }

    pub fn max_concurrent_creates(&self) -> u32 {
        self.max_concurrent_creates
    }

    /// Reserve resources for one sandbox. The semaphore permit is held for the
    /// lifetime of the returned reservation, so the node cannot start more
    /// sandboxes than `max_concurrent_creates` at once.
    pub async fn admit(self: &Arc<Self>, req: Resources) -> Result<Reservation, AdmissionError> {
        let permit = self
            .starting
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| AdmissionError::CreateConcurrency)?;

        let mut used = self
            .used
            .lock()
            .map_err(|_| AdmissionError::CreateConcurrency)?;

        if used.sandboxes >= self.max_sandboxes {
            return Err(AdmissionError::SandboxLimit);
        }
        if used.cpu_millicores + req.cpu_millicores as u64 > self.capacity.cpu_millicores as u64 {
            return Err(AdmissionError::CpuExhausted);
        }
        if used.memory_mb + req.memory_mb > self.capacity.memory_mb {
            return Err(AdmissionError::MemoryExhausted);
        }

        used.cpu_millicores += req.cpu_millicores as u64;
        used.memory_mb += req.memory_mb;
        used.sandboxes += 1;
        self.in_flight_creates.fetch_add(1, Ordering::Relaxed);

        Ok(Reservation {
            controller: self.clone(),
            resources: req,
            permit: Some(permit),
        })
    }

    /// Returns (allocatable CPU, allocatable memory, free sandbox slots).
    pub fn allocatable(&self) -> (u32, u64, u32) {
        let used = self
            .used
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cpu = self
            .capacity
            .cpu_millicores
            .saturating_sub(used.cpu_millicores as u32);
        let memory = self.capacity.memory_mb.saturating_sub(used.memory_mb);
        let slots = self.max_sandboxes.saturating_sub(used.sandboxes);
        (cpu, memory, slots)
    }

    pub fn in_flight_creates(&self) -> u64 {
        self.in_flight_creates.load(Ordering::Relaxed)
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.permit.take().is_some() {
            self.controller
                .in_flight_creates
                .fetch_sub(1, Ordering::Relaxed);
        }
        if let Ok(mut used) = self.controller.used.lock() {
            used.cpu_millicores = used
                .cpu_millicores
                .saturating_sub(self.resources.cpu_millicores as u64);
            used.memory_mb = used.memory_mb.saturating_sub(self.resources.memory_mb);
            used.sandboxes = used.sandboxes.saturating_sub(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn admits_within_capacity() {
        let controller = Arc::new(AdmissionController::new(
            Resources {
                cpu_millicores: 2000,
                memory_mb: 2048,
            },
            4,
            2,
        ));

        let reservation = controller
            .admit(Resources {
                cpu_millicores: 1000,
                memory_mb: 1024,
            })
            .await
            .expect("first admission should fit");
        assert_eq!(controller.allocatable(), (1000, 1024, 3));
        drop(reservation);
        assert_eq!(controller.allocatable(), (2000, 2048, 4));
    }

    #[tokio::test]
    async fn rejects_over_memory() {
        let controller = Arc::new(AdmissionController::new(
            Resources {
                cpu_millicores: 2000,
                memory_mb: 1024,
            },
            4,
            2,
        ));

        let err = controller
            .admit(Resources {
                cpu_millicores: 1000,
                memory_mb: 2048,
            })
            .await
            .expect_err("over-memory admission should fail");
        assert_eq!(err, AdmissionError::MemoryExhausted);
    }

    #[tokio::test]
    async fn rejects_over_sandbox_limit() {
        let controller = Arc::new(AdmissionController::new(
            Resources {
                cpu_millicores: 4000,
                memory_mb: 4096,
            },
            1,
            2,
        ));

        let _first = controller
            .admit(Resources {
                cpu_millicores: 1000,
                memory_mb: 1024,
            })
            .await
            .expect("first admission should fit");
        let err = controller
            .admit(Resources {
                cpu_millicores: 1000,
                memory_mb: 1024,
            })
            .await
            .expect_err("second admission should hit the sandbox limit");
        assert_eq!(err, AdmissionError::SandboxLimit);
    }
}
