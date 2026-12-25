//! What is learned from finished attempts: needed memory and duration. Leaky integrators with regularization.

/// How much one new observation lets an old maximum fade.
const FADE: f64 = 0.02;
const FEW: u32 = 10;
/// Observations after which the largest need says something about the next one.
const SOME: u32 = 3;
/// The prior for the spread of durations, on a logarithmic scale, and its weight in observations.
const PRIOR_VARIANCE: f64 = 1.0;
const PRIOR_WEIGHT: f64 = 2.0;
/// Caps are never smaller than this: the smallest programs vary most.
pub const LEAST_CAP: u64 = 64 << 20;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Estimate {
    memory: f64,
    memory_count: u32,
    log_mean: f64,
    log_variance: f64,
    count: u32,
    /// Observations since the program last changed.
    fresh: u32,
}

impl Estimate {
    /// `peak` is memory the kernel cannot reclaim. An attempt that was killed for memory needed at least its cap.
    pub fn learn_memory(&mut self, peak: u64) {
        if peak == 0 {
            return;
        }
        let peak = peak as f64;
        self.memory = peak.max(self.memory + FADE * (peak - self.memory));
        self.memory_count = self.memory_count.saturating_add(1);
        self.fresh = self.fresh.saturating_add(1);
    }

    /// Only complete attempts say how long the work takes.
    pub fn learn_duration(&mut self, seconds: f64) {
        let x = seconds.max(1e-3).ln();
        self.count = self.count.saturating_add(1);
        // The mean of all observations at first, then a leaky integrator over about the last 30.
        let rate = (1.0 / f64::from(self.count)).max(1.0 / 30.0);
        let difference = x - self.log_mean;
        self.log_mean += rate * difference;
        self.log_variance = (1.0 - rate) * (self.log_variance + rate * difference * difference);
    }

    pub fn program_changed(&mut self) {
        self.fresh = 0;
    }

    /// The hard cap for the next attempt, or `None` without history.
    pub fn cap(&self) -> Option<u64> {
        if self.memory_count == 0 {
            return None;
        }
        let margin = if self.fresh < FEW { 1.5 } else { 1.2 };
        Some(((self.memory * margin) as u64).max(LEAST_CAP))
    }

    /// The largest need seen, slowly fading.
    pub fn largest(&self) -> u64 {
        self.memory as u64
    }

    /// What the next attempt will probably need at most, once a few have shown it. The cap adds a margin to it.
    pub fn expected(&self) -> Option<u64> {
        (self.memory_count >= SOME).then(|| self.largest())
    }

    /// The range that should contain 80 % of durations. Run times are heavy-tailed, so it is symmetric in the logarithm.
    pub fn duration(&self) -> Option<(f64, f64)> {
        if self.count == 0 {
            return None;
        }
        let n = f64::from(self.count.min(30));
        let variance = (n * self.log_variance + PRIOR_WEIGHT * PRIOR_VARIANCE) / (n + PRIOR_WEIGHT);
        let half = 1.2816 * variance.sqrt();
        Some(((self.log_mean - half).exp(), (self.log_mean + half).exp()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const G: u64 = 1 << 30;

    #[test]
    fn nothing_is_known_at_first() {
        let e = Estimate::default();
        assert_eq!((e.cap(), e.duration(), e.largest()), (None, None, 0));
    }

    #[test]
    fn the_cap_has_a_wide_margin_at_first() {
        let mut e = Estimate::default();
        e.learn_memory(G);
        assert_eq!(e.cap(), Some(G + G / 2));
        for _ in 0..20 {
            e.learn_memory(G);
        }
        assert_eq!(e.cap(), Some((G as f64 * 1.2) as u64));
    }

    #[test]
    fn a_new_program_widens_the_margin() {
        let mut e = Estimate::default();
        (0..20).for_each(|_| e.learn_memory(G));
        e.program_changed();
        assert_eq!(e.cap(), Some(G + G / 2));
    }

    #[test]
    fn the_largest_need_counts_not_the_average() {
        let mut e = Estimate::default();
        (0..50).for_each(|_| e.learn_memory(G));
        e.learn_memory(8 * G);
        e.learn_memory(G);
        assert!(e.largest() > 7 * G);
    }

    #[test]
    fn a_need_is_expected_after_a_few_observations() {
        let mut e = Estimate::default();
        for i in 1..=4 {
            e.learn_memory(G);
            assert_eq!(e.expected(), (i >= 3).then_some(G));
        }
    }

    #[test]
    fn old_maxima_fade() {
        let mut e = Estimate::default();
        e.learn_memory(8 * G);
        (0..300).for_each(|_| e.learn_memory(G));
        assert!(e.largest() < G + G / 10, "{}", e.largest());
        assert!(e.largest() >= G);
    }

    #[test]
    fn tiny_programs_get_a_floor_and_zero_is_no_observation() {
        let mut e = Estimate::default();
        e.learn_memory(0);
        assert_eq!(e.cap(), None);
        e.learn_memory(1000);
        assert_eq!(e.cap(), Some(LEAST_CAP));
    }

    #[test]
    fn duration_is_a_range_around_the_typical_value() {
        let mut e = Estimate::default();
        e.learn_duration(100.0);
        let (low, high) = e.duration().unwrap();
        assert!(low < 50.0 && high > 200.0, "one observation says little: {low} {high}");
        (0..100).for_each(|_| e.learn_duration(100.0));
        let (low, high) = e.duration().unwrap();
        assert!(low > 65.0 && low < 100.0 && high > 100.0 && high < 150.0, "{low} {high}");
    }

    #[test]
    fn duration_follows_a_change() {
        let mut e = Estimate::default();
        (0..50).for_each(|_| e.learn_duration(10.0));
        (0..200).for_each(|_| e.learn_duration(1000.0));
        let (low, high) = e.duration().unwrap();
        assert!(low > 500.0 && high < 2000.0, "{low} {high}");
    }

    #[test]
    fn a_wide_spread_gives_a_wide_range() {
        let mut e = Estimate::default();
        (0..100).for_each(|i| e.learn_duration(if i % 2 == 0 { 1.0 } else { 100.0 }));
        let (low, high) = e.duration().unwrap();
        assert!(low < 2.0 && high > 50.0, "{low} {high}");
    }

    #[test]
    fn strange_durations_stay_finite() {
        let mut e = Estimate::default();
        e.learn_duration(0.0);
        e.learn_duration(-5.0);
        let (low, high) = e.duration().unwrap();
        assert!(low.is_finite() && high.is_finite());
    }
}
