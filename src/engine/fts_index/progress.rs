use std::time::Instant;

#[derive(Default)]
pub(super) struct Meter {
    pub(super) since: Option<Instant>,
    pub(super) finished: usize,
}

impl Meter {
    pub(super) fn start(&mut self) {
        self.since.get_or_insert_with(Instant::now);
    }

    pub(super) fn snapshot(&self, active: usize, limit: usize, pending: usize) -> Progress {
        let elapsed = self.since.map_or(0., |s| s.elapsed().as_secs_f64());
        let rate = if elapsed > 0. && pending > 0 {
            self.finished as f64 / elapsed
        } else {
            0.
        };
        Progress {
            active,
            limit,
            pending,
            rate,
        }
    }
}

pub struct Progress {
    pub active: usize,
    pub limit: usize,
    pub pending: usize,
    pub rate: f64,
}
