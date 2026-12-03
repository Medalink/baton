use std::time::{Duration, Instant};

const SLACK: Duration = Duration::from_millis(100);

pub struct Pacer {
    nanos_per_byte: f64,
    next: Instant,
}

impl Pacer {
    pub fn new(mbps: u32) -> Self {
        Self {
            nanos_per_byte: 8000.0 / f64::from(mbps),
            next: Instant::now(),
        }
    }

    pub fn wait(&self) -> Duration {
        self.next
            .saturating_duration_since(Instant::now())
            .saturating_sub(SLACK)
    }

    pub fn sent(&mut self, bytes: usize) {
        let cost = Duration::from_nanos((bytes as f64 * self.nanos_per_byte) as u64);
        self.next = self.next.max(Instant::now()) + cost;
    }
}
