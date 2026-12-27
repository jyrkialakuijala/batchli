//! Statistics for making Batchli better: what the journal does not know. How busy the computer was, who waited for what,
//! how jobs used their memory over time, and which commands agents got wrong.
//!
//! They are in the file `statistics` beside `log`, in the same form and limited in the same way. Losing them does no harm:
//! nothing is decided from them while the service runs. `batchli statistics` summarizes them together with the journal.

use crate::computer::{self, Load};
use crate::log::{Level, Log};
use batchli_core::message::Message;
use batchli_core::schedule::{Config, Reason};
use std::collections::BTreeMap;
use std::path::Path;

pub const FILE: &str = "statistics";
/// Seconds between two lines about the computer, while there is work and otherwise.
const PERIOD: f64 = 60.0;
const PERIOD_IDLE: f64 = 600.0;
/// A longer step means that the computer slept or the service was held up. Nothing is known about that time.
const LONGEST_STEP: f64 = 15.0;
/// Mistakes that are noted in one period: a program that repeats one for ever must not push out everything else.
const MISTAKES: u32 = 20;
/// Jobs that were observed for less than this many seconds say nothing about memory over time.
const SHORTEST_JOB: f64 = 5.0;

/// The present moment, as the service sees it.
pub struct Moment<'a> {
    pub memory_available: u64,
    pub disk_free: u64,
    pub jobs: usize,
    /// How many of them are tentative. Their caps are not in the next number.
    pub tentative: usize,
    /// The caps of the running jobs together, and what they use.
    pub memory_granted: u64,
    pub memory_used: u64,
    pub cpus_granted: u32,
    /// CPU time in seconds that jobs have used since the last moment.
    pub cpu: f64,
    pub waiting: &'a BTreeMap<u64, Reason>,
    /// Queries at the AI model that run, and that wait.
    pub ai: (usize, usize),
}

/// How one job used memory while it was observed.
#[derive(Clone, Copy, Debug, Default)]
pub struct Profile {
    last: Option<f64>,
    observed: f64,
    /// Memory times time.
    area: f64,
    peak: u64,
    /// Seconds after the start at which the largest use was seen first.
    peak_at: f64,
}

impl Profile {
    pub fn add(&mut self, memory: u64, elapsed: f64) {
        let step = (elapsed - self.last.unwrap_or(elapsed)).clamp(0.0, LONGEST_STEP);
        self.last = Some(elapsed);
        self.observed += step;
        self.area += memory as f64 * step;
        if memory > self.peak {
            (self.peak, self.peak_at) = (memory, elapsed);
        }
    }
}

/// Integrals over the time since the last line.
#[derive(Debug, Default)]
struct Sums {
    seconds: f64,
    memory_available: f64,
    jobs: f64,
    tentative: f64,
    memory_granted: f64,
    memory_used: f64,
    cpus_granted: f64,
    cpu: f64,
    ai: (f64, f64),
    /// Seconds in which at least one query ran.
    ai_busy: f64,
    waits: BTreeMap<(u64, &'static str), f64>,
}

pub struct Statistics {
    log: Log,
    last: Option<f64>,
    sums: Sums,
    least_available: u64,
    load: Option<(f64, Load)>,
    requests: BTreeMap<String, u32>,
    mistakes: u32,
}

fn word(reason: Reason) -> &'static str {
    match reason {
        Reason::Memory => "memory",
        Reason::MemoryOutside => "memory_outside",
        Reason::Cpus => "cpus",
        Reason::Gpu => "gpu",
        Reason::Disk => "disk",
        Reason::Recovery => "recovery",
        Reason::Exclusive => "exclusive",
        Reason::LargeJob => "large_job",
        Reason::After => "after",
        Reason::Jobs => "own_limit",
    }
}

impl Statistics {
    pub fn open(root: &Path) -> Self {
        Statistics {
            log: Log::named(root, FILE),
            last: None,
            sums: Sums::default(),
            least_available: u64::MAX,
            load: None,
            requests: BTreeMap::new(),
            mistakes: 0,
        }
    }

    /// The settings in force from now on. Without them the numbers after this line could not be judged.
    pub fn settings(&mut self, version: &str, c: &Config, now: f64) {
        let mut m = Message::new("settings").with("version", version);
        m.push_some("memory", computer::memory("MemTotal").ok());
        let m = m
            .with("pool_memory", c.pool_memory)
            .with("pool_cpus", c.pool_cpus)
            .with("gpus", c.gpus)
            .with("reserve_memory", c.reserve_memory)
            .with("least_free_memory", c.least_free_memory)
            .with("danger_memory", c.danger_memory)
            .with("first_memory", c.first_memory)
            .with("other_job_memory", c.other_job_memory)
            .with("patience", c.patience)
            .with("tentative", u8::from(c.tentative))
            .with("raise_caps", u8::from(c.raise_caps))
            .with("ai_queries", c.ai_queries)
            .with("ai_context", c.ai_context);
        let m = c.shares.iter().fold(m, |m, (folder, share)| m.with("share", format!("{share} {folder}")));
        self.log.add(Level::Info, &m, now);
    }

    pub fn request(&mut self, verb: &str) {
        *self.requests.entry(verb.to_string()).or_insert(0) += 1;
    }

    /// A command that was refused: it shows which form of it people and agents expect.
    pub fn mistake(&mut self, by: Option<&str>, verb: Option<&str>, problem: &str, now: f64) {
        self.mistakes += 1;
        if self.mistakes <= MISTAKES {
            let mut m = Message::new("mistake");
            m.push_some("by", by);
            m.push_some("verb", verb);
            self.log.add(Level::Info, &m.with("problem", problem.chars().take(200).collect::<String>()), now);
        }
    }

    pub fn job(&mut self, (run, item): (u64, u32), attempt: u32, p: &Profile, now: f64) {
        if p.observed >= SHORTEST_JOB {
            let m = Message::new("job").with("run", run).with("index", item).with("attempt", attempt);
            let m = m.with("observed", format!("{:.0}", p.observed)).with("mean_memory", (p.area / p.observed) as u64);
            self.log.add(Level::Info, &m.with("peak_memory", p.peak).with("peak_at", format!("{:.0}", p.peak_at)), now);
        }
    }

    /// Called in every round. It costs a few additions; a line is written once in a period.
    pub fn moment(&mut self, m: &Moment, now: f64) {
        let step = (now - self.last.unwrap_or(now)).max(0.0);
        self.last = Some(now);
        self.least_available = self.least_available.min(m.memory_available);
        self.load.get_or_insert_with(|| (now, computer::load()));
        if step <= LONGEST_STEP {
            let s = &mut self.sums;
            s.seconds += step;
            s.memory_available += m.memory_available as f64 * step;
            s.jobs += m.jobs as f64 * step;
            s.tentative += m.tentative as f64 * step;
            s.memory_granted += m.memory_granted as f64 * step;
            s.memory_used += m.memory_used as f64 * step;
            s.cpus_granted += f64::from(m.cpus_granted) * step;
            s.cpu += m.cpu;
            s.ai = (s.ai.0 + m.ai.0 as f64 * step, s.ai.1 + m.ai.1 as f64 * step);
            s.ai_busy += if m.ai.0 > 0 { step } else { 0.0 };
            for (run, reason) in m.waiting {
                *s.waits.entry((*run, word(*reason))).or_insert(0.0) += step;
            }
        }
        let idle = self.sums.jobs == 0.0 && self.sums.waits.is_empty() && self.sums.ai == (0.0, 0.0);
        if self.sums.seconds >= if idle { PERIOD_IDLE } else { PERIOD } {
            self.write(m.disk_free, now);
        }
    }

    fn write(&mut self, disk_free: u64, now: f64) {
        let s = std::mem::take(&mut self.sums);
        let mean = |sum: f64| (sum / s.seconds) as u64;
        let number = |sum: f64| format!("{:.2}", sum / s.seconds);
        let m = Message::new("computer")
            .with("seconds", format!("{:.1}", s.seconds))
            .with("memory_available", mean(s.memory_available))
            .with("memory_available_least", self.least_available)
            .with("disk_free", disk_free)
            .with("jobs", number(s.jobs))
            .with("tentative", number(s.tentative))
            .with("memory_granted", mean(s.memory_granted))
            .with("memory_used", mean(s.memory_used))
            .with("cpus_granted", number(s.cpus_granted))
            .with("cpus_used", number(s.cpu));
        let mut m = m;
        if s.ai != (0.0, 0.0) {
            m = m.with("ai_running", number(s.ai.0)).with("ai_waiting", number(s.ai.1)).with("ai_busy", format!("{:.1}", s.ai_busy));
        }
        let load = computer::load();
        if let Some((since, old)) = self.load.replace((now, load)) {
            let rate = |new: Option<f64>, old: Option<f64>| Some(format!("{:.3}", ((new? - old?) / (now - since).max(1.0)).max(0.0)));
            m.push_some("cpus_busy", rate(load.busy, old.busy));
            m.push_some("pressure_cpu", rate(load.cpu, old.cpu));
            m.push_some("pressure_memory", rate(load.memory, old.memory));
            m.push_some("pressure_io", rate(load.io, old.io));
        }
        for ((run, reason), seconds) in &s.waits {
            m.push("wait", format!("{run} {reason} {seconds:.0}"));
        }
        for (verb, count) in std::mem::take(&mut self.requests) {
            m.push("requests", format!("{verb} {count}"));
        }
        if self.mistakes > MISTAKES {
            m.push("mistakes_left_out", self.mistakes - MISTAKES);
        }
        self.mistakes = 0;
        self.least_available = u64::MAX;
        self.log.add(Level::Info, &m, now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::testing::Folder;

    fn lines(f: &Folder) -> Vec<Message> {
        crate::log::read(&f.0, FILE).into_iter().map(|(_, m)| m).collect()
    }
    fn moment(waiting: &BTreeMap<u64, Reason>, jobs: usize) -> Moment<'_> {
        let (memory_granted, memory_used) = (100 * jobs as u64, 50 * jobs as u64);
        Moment { memory_available: 1000, disk_free: 7, jobs, tentative: 0, memory_granted, memory_used, cpus_granted: 2, cpu: 0.25, waiting, ai: (jobs, jobs.min(1)) }
    }

    #[test]
    fn a_line_has_means_over_its_period() {
        let f = Folder::new();
        let mut s = Statistics::open(&f.0);
        let waiting = BTreeMap::from([(3, Reason::Cpus)]);
        for i in 0..=240 {
            // Nothing waits in the second half, and then twice as many jobs run.
            let late = i > 120;
            s.moment(&moment(if late { const { &BTreeMap::new() } } else { &waiting }, 1 + usize::from(late)), f64::from(i) * 0.25);
        }
        let all = lines(&f);
        assert_eq!(all.len(), 1);
        let get = |k: &str| all[0].get(k).unwrap();
        assert_eq!((get("seconds"), get("jobs"), get("memory_granted"), get("memory_used")), ("60.0", "1.50", "150", "75"));
        assert_eq!((get("ai_running"), get("ai_waiting"), get("ai_busy")), ("1.50", "1.00", "60.0"));
        assert_eq!((get("cpus_used"), get("wait"), get("memory_available_least")), ("1.00", "3 cpus 30", "1000"));
    }

    #[test]
    fn an_idle_computer_writes_little_and_sleep_is_not_counted() {
        let f = Folder::new();
        let mut s = Statistics::open(&f.0);
        let none = BTreeMap::new();
        (0..=1200).for_each(|i| s.moment(&moment(&none, 0), f64::from(i)));
        assert_eq!(lines(&f).len(), 2);
        s.moment(&moment(&none, 1), 90_000.0);
        assert_eq!(lines(&f).len(), 2, "nobody saw what happened in that time");
        // A clock that is set back does no harm.
        s.moment(&moment(&none, 1), 5.0);
        (5..=65).for_each(|i| s.moment(&moment(&none, 1), f64::from(i)));
        assert_eq!(lines(&f)[2].get("seconds"), Some("60.0"));
    }

    #[test]
    fn the_memory_of_a_job_over_time() {
        let f = Folder::new();
        let mut s = Statistics::open(&f.0);
        let mut p = Profile::default();
        (0..=10).for_each(|t| p.add(if t == 8 { 500 } else { 100 }, f64::from(t)));
        s.job((4, 2), 1, &p, 0.0);
        s.job((4, 3), 1, &Profile::default(), 0.0);
        let all = lines(&f);
        assert_eq!(all.len(), 1, "a job that was hardly seen is left out");
        let get = |k: &str| all[0].get(k).unwrap();
        assert_eq!((get("run"), get("index"), get("mean_memory"), get("peak_memory"), get("peak_at")), ("4", "2", "140", "500", "8"));
    }

    #[test]
    fn repeated_mistakes_do_not_fill_the_file() {
        let f = Folder::new();
        let mut s = Statistics::open(&f.0);
        (0..1000).for_each(|_| s.mistake(None, Some("run"), &"é".repeat(9999), 0.0));
        assert_eq!(lines(&f).len(), MISTAKES as usize);
        let none = BTreeMap::new();
        (0..=60).for_each(|i| s.moment(&moment(&none, 1), f64::from(i)));
        assert_eq!(lines(&f).last().unwrap().get("mistakes_left_out"), Some("980"));
    }
}
