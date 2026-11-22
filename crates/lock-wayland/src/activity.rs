use std::time::{Duration, Instant};

pub struct Activity {
    timeout: Option<Duration>,
    last: Option<Instant>,
    pub blanked: bool,
    interacted: bool,
}
impl Activity {
    pub fn new(timeout: Option<Duration>) -> Self {
        Self {
            timeout,
            last: None,
            blanked: false,
            interacted: false,
        }
    }
    pub fn confirmed(&mut self, now: Instant) {
        self.last = Some(now);
    }
    pub fn tick(&mut self, now: Instant) -> bool {
        if !self.blanked
            && self
                .timeout
                .zip(self.last)
                .is_some_and(|(timeout, last)| now.duration_since(last) >= timeout)
        {
            self.blanked = true;
            return true;
        }
        false
    }
    /// (consume this input as wake-only, first interaction after confirmation).
    pub fn input(&mut self, now: Instant) -> (bool, bool) {
        if self.last.is_none() {
            return (false, false);
        }
        self.last = Some(now);
        let wake = std::mem::replace(&mut self.blanked, false);
        let first = !std::mem::replace(&mut self.interacted, true);
        (wake, first)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_confirmed_inactivity_blanks_and_wake_is_not_auth() {
        let t = Instant::now();
        let mut a = Activity::new(Some(Duration::from_secs(2)));
        assert!(!a.tick(t + Duration::from_secs(10)));
        a.confirmed(t);
        assert!(!a.tick(t + Duration::from_secs(1)));
        assert!(a.tick(t + Duration::from_secs(2)));
        assert!(!a.tick(t + Duration::from_secs(3)));
        assert_eq!(a.input(t + Duration::from_secs(3)), (true, true));
        assert!(!a.blanked);
        assert!(!a.tick(t + Duration::from_secs(4)));
        assert_eq!(a.input(t + Duration::from_secs(4)), (false, false));
        assert!(a.tick(t + Duration::from_secs(6)));
        assert_eq!(a.input(t + Duration::from_secs(7)), (true, false));
    }
    #[test]
    fn disabled_still_reports_first_interaction() {
        let t = Instant::now();
        let mut a = Activity::new(None);
        a.confirmed(t);
        assert!(!a.tick(t + Duration::from_secs(999)));
        assert_eq!(a.input(t), (false, true));
    }
}
