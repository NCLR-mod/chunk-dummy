// Bounded confirmation/retry policy for the engine's asynchronous dimension
// transition. A successful request is not the same thing as a completed trip.
const RETRY_INTERVAL: u16 = 20;
const TIMEOUT: u16 = 100;
const MAX_ATTEMPTS: u8 = 3;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Step { Wait, Retry, Arrived, Failed }

#[derive(Clone, Default)]
pub(crate) struct Tracker {
    elapsed: u16,
    last_attempt: u16,
    attempts: u8,
}

impl Tracker {
    pub(crate) fn sent(&mut self) {
        self.last_attempt = self.elapsed;
        self.attempts = self.attempts.saturating_add(1);
    }

    pub(crate) fn tick(&mut self, arrived: bool, ready: bool) -> Step {
        self.elapsed = self.elapsed.saturating_add(1);
        if arrived { return Step::Arrived; }
        if self.elapsed >= TIMEOUT { return Step::Failed; }
        if ready && self.attempts < MAX_ATTEMPTS
            && (self.attempts == 0 || self.elapsed - self.last_attempt >= RETRY_INTERVAL) {
            return Step::Retry;
        }
        Step::Wait
    }
}

pub(crate) fn at_destination(same_dimension: bool, actual: [f64; 3], goal: [f64; 3]) -> bool {
    same_dimension && actual.iter().zip(goal).map(|(x, y)| (x-y)*(x-y)).sum::<f64>() <= 16.0
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn submitted_not_arrived() {
        let mut t = Tracker::default();
        t.sent();
        assert_eq!(t.tick(false, true), Step::Wait);
        assert_eq!(t.tick(true, true), Step::Arrived);
    }
    #[test]
    fn cross_dimension_same_coordinates_is_not_arrival() {
        assert!(!at_destination(false, [0.0; 3], [0.0; 3]));
        assert!(at_destination(true, [1.0, 0.0, 0.0], [0.0; 3]));
        assert!(!at_destination(true, [10.0, 0.0, 0.0], [0.0; 3]));
    }
    #[test]
    fn rejected_trip_retries_with_limit() {
        let mut t = Tracker::default();
        t.sent();
        let mut sent = 1;
        for _ in 0..99 {
            if t.tick(false, true) == Step::Retry { t.sent(); sent += 1; }
        }
        assert_eq!(sent, 3);
        assert_eq!(t.tick(false, true), Step::Failed);
    }
    #[test]
    fn player_unavailable_does_not_consume_retry_budget() {
        let mut t = Tracker::default();
        for _ in 0..5 { assert_eq!(t.tick(false, false), Step::Wait); }
        assert_eq!(t.tick(false, true), Step::Retry);
    }
}
