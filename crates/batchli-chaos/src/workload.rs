//! What the agents want to run. It depends only on the seed, so every scenario gets the same agents with the same
//! experiments in the same order.

use batchli_core::random::{splitmix64, Random};

pub const MIB: f64 = (1u64 << 20) as f64;
pub const GIB: f64 = (1u64 << 30) as f64;
const HOUR: f64 = 3600.0;

/// The most work in one experiment, in seconds of the whole computer.
const LARGEST_EXPERIMENT: f64 = 0.5 * HOUR;
/// How many programs have one item that allocates without limit.
const LEAKING: f64 = 0.003;

#[derive(Clone, Copy, Debug)]
pub struct Computer {
    pub memory: f64,
    pub swap: f64,
    pub threads: u32,
}

/// One process, or one item of an experiment.
#[derive(Clone, Copy, Debug)]
pub struct Task {
    /// Bytes at the most. A leaking task ignores it.
    pub peak: f64,
    /// Seconds, if it gets all threads that it asks for.
    pub duration: f64,
    /// The part of its duration until the peak is reached.
    pub ramp: f64,
    pub threads: u32,
    pub leaks: bool,
}

impl Task {
    /// Seconds of the whole computer: its largest share of memory or threads, times its duration.
    pub fn size(&self, c: &Computer) -> f64 {
        (self.peak / c.memory).max(f64::from(self.threads) / f64::from(c.threads)) * self.duration
    }
}

#[derive(Clone, Debug)]
pub struct Experiment {
    /// The number of the program: later experiments often run a new version of the same one.
    pub program: u32,
    pub items: Vec<Task>,
    pub threads: u32,
    /// What the agent believes one item needs.
    pub guess: f64,
    /// Uniform in `[0, 1)`; compared with the probabilities of a scenario.
    pub care: f64,
    pub bypass: f64,
    /// The agent goes on without waiting for the results.
    pub parallel: bool,
    /// Seconds of thought before it, at average activity.
    pub thought: f64,
}

pub struct Agent {
    random: Random,
    quick: Random,
    program: u32,
    peak: f64,
    duration: f64,
    threads: u32,
    /// Memory of the agent's own process.
    pub memory: f64,
}

/// Independent streams of random numbers from one seed.
pub fn stream(seed: u64, purpose: u64, number: u64) -> Random {
    let mut state = seed;
    let mut mixed = splitmix64(&mut state) ^ purpose;
    mixed = splitmix64(&mut mixed) ^ number;
    Random::new(splitmix64(&mut mixed))
}

impl Agent {
    pub fn new(seed: u64, number: u64) -> Self {
        let mut random = stream(seed, 1, number);
        let memory = random.log_uniform(0.3 * GIB, 1.5 * GIB);
        Agent { random, quick: stream(seed, 2, number), program: 0, peak: 0.0, duration: 0.0, threads: 1, memory }
    }

    pub fn next_experiment(&mut self, c: &Computer) -> Experiment {
        let r = &mut self.random;
        let new = self.program == 0 || r.uniform() < 0.3;
        if new {
            self.program += 1;
            self.peak = r.log_uniform(50.0 * MIB, c.memory / 4.0);
            self.duration = r.log_uniform(5.0, HOUR);
            self.threads = r.log_uniform(1.0, 9.0) as u32;
        }
        let one = Task { peak: self.peak, duration: self.duration, ramp: 0.0, threads: self.threads, leaks: false };
        let most = (LARGEST_EXPERIMENT / one.size(c)).max(1.0);
        let count = r.log_uniform(1.0, 301.0).min(most) as usize;
        let ramp = 0.05 + 0.55 * r.uniform();
        let mut items: Vec<Task> = (0..count)
            .map(|_| Task {
                peak: (self.peak * (0.3 * r.normal()).exp()).min(c.memory * 0.55),
                duration: self.duration * (0.3 * r.normal()).exp(),
                ramp,
                ..one
            })
            .collect();
        if new && r.uniform() < LEAKING {
            let bad = r.below(count as u64) as usize;
            items[bad].leaks = true;
        }
        // A program that ran before is known better than a new one.
        let error = if new { 0.7 } else { 0.2 };
        Experiment {
            program: self.program,
            items,
            threads: self.threads,
            guess: (self.peak * (error * r.normal()).exp()).min(c.memory / 2.0),
            care: r.uniform(),
            bypass: r.uniform(),
            parallel: r.uniform() < 0.3,
            thought: r.log_uniform(HOUR / 3.0, 16.0 * HOUR),
        }
    }

    /// A build, a test or another quick command that never goes through a queue, and the time until the next one.
    pub fn next_quick(&mut self) -> (Task, f64) {
        let r = &mut self.quick;
        let task = Task {
            peak: r.log_uniform(20.0 * MIB, 8.0 * GIB),
            duration: r.log_uniform(1.0, 600.0),
            ramp: 0.05 + 0.55 * r.uniform(),
            threads: r.log_uniform(1.0, 17.0) as u32,
            leaks: false,
        };
        (task, r.log_uniform(30.0, HOUR))
    }
}

/// How busy the agents are together: 1/f noise from leaky integrators, one per factor of four in time.
pub struct Activity {
    levels: Vec<f64>,
}

const STEP: f64 = 60.0;

impl Activity {
    pub fn new(seed: u64, seconds: f64) -> Self {
        let mut r = stream(seed, 3, 0);
        let times: Vec<f64> = (0..7).map(|k| 120.0 * 4f64.powi(k)).collect();
        let mut states: Vec<f64> = times.iter().map(|_| r.normal()).collect();
        let scale = 0.6 / (times.len() as f64).sqrt();
        let levels = (0..=(seconds / STEP) as usize)
            .map(|_| {
                for (s, t) in states.iter_mut().zip(&times) {
                    let keep = (-STEP / t).exp();
                    *s = keep * *s + (1.0 - keep * keep).sqrt() * r.normal();
                }
                (scale * states.iter().sum::<f64>()).exp()
            })
            .collect();
        Activity { levels }
    }

    pub fn at(&self, time: f64) -> f64 {
        self.levels[((time / STEP) as usize).min(self.levels.len() - 1)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const C: Computer = Computer { memory: 128.0 * GIB, swap: 8.0 * GIB, threads: 32 };

    #[test]
    fn the_same_seed_gives_the_same_experiments() {
        let list = |seed| {
            let mut a = Agent::new(seed, 3);
            (0..50).map(|_| format!("{:?}", a.next_experiment(&C))).collect::<Vec<_>>()
        };
        assert_eq!(list(1), list(1));
        assert_ne!(list(1), list(2));
    }

    #[test]
    fn jobs_have_all_sizes_and_fit_the_computer() {
        let mut a = Agent::new(1, 0);
        let all: Vec<Experiment> = (0..3000).map(|_| a.next_experiment(&C)).collect();
        let share = |low: f64, high: f64| {
            all.iter().filter(|e| (low * GIB..high * GIB).contains(&e.items[0].peak)).count() as f64 / all.len() as f64
        };
        assert!(share(0.0, 1.0) > 0.25 && share(1.0, 8.0) > 0.15 && share(8.0, 71.0) > 0.1);
        assert!(all.iter().all(|e| !e.items.is_empty() && e.items.iter().all(|t| t.peak < 0.56 * C.memory && t.threads <= 8)));
    }

    #[test]
    fn activity_is_around_one_and_varies() {
        let a = Activity::new(1, 1e7);
        let logs: Vec<f64> = a.levels.iter().map(|l| l.ln()).collect();
        let mean = logs.iter().sum::<f64>() / logs.len() as f64;
        let deviation = (logs.iter().map(|l| (l - mean).powi(2)).sum::<f64>() / logs.len() as f64).sqrt();
        assert!(mean.abs() < 0.2 && (0.4..0.8).contains(&deviation), "{mean} {deviation}");
    }
}
