//! Which item starts next, with which cap, and which job ends first when the computer is short of memory.

use crate::arguments::Limits;
use crate::outcome::{larger_cap, Cause};
use crate::state::{Attempt, Run, State};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};

/// Time constant of the leaky average of each project's usage.
const USAGE_TIME: f64 = 3600.0;
/// Seconds that a running job without a prediction is expected to go on, at least.
const UNKNOWN: f64 = 60.0;
/// This part of the pool must stay free above the least free memory when a tentative job starts, so that it is not ended for
/// a small change.
const TENTATIVE_MARGIN: f64 = 0.05;
/// The longest tentative job in seconds, by the cautious prediction: more work would be lost with it.
const TENTATIVE_LONGEST: f64 = 3600.0;
/// Seconds after which the use of an unknown program says something about its need.
const WATCHED: f64 = 60.0;
/// The brake is so far below the cap, as a part of it and at the most: the rest is of less use for file cache.
const BRAKE: u64 = 10;
const BRAKE_MOST: u64 = 2 << 30;

#[derive(Clone, Debug)]
pub struct Config {
    /// What jobs may use together.
    pub pool_memory: u64,
    pub pool_cpus: u32,
    pub gpus: u32,
    /// Memory and disk that must stay free for people and agents.
    pub reserve_memory: u64,
    /// Tentative jobs may use more than the pool while this much stays free. Below it they end.
    pub least_free_memory: u64,
    pub reserve_disk: u64,
    /// Below this much free disk space the job that has written the most is ended.
    pub danger_disk: u64,
    /// The most that one job may write to stdout, stderr and its reports together.
    pub log_limit: u64,
    /// Seconds after the end of a run until the outputs of its failed attempts, and the logs of its items, are deleted.
    pub keep_failed_output: f64,
    pub keep_logs: f64,
    /// The cap of a program that has never run.
    pub first_memory: u64,
    /// Directories of projects with a share of their own, in percent. The others divide what is left.
    pub shares: Vec<(String, f64)>,
    /// The most memory for one job of the other projects.
    pub other_job_memory: u64,
    /// How long a large job waits before smaller ones may no longer pass it.
    pub patience: f64,
    /// Below this much free memory jobs are ended, and for how long nothing starts afterwards.
    pub danger_memory: u64,
    pub pause: f64,
    /// Whether jobs may start in memory that was granted to others who do not use it.
    pub tentative: bool,
    /// Whether the cap of a running job is raised when the job reaches it and there is memory.
    pub raise_caps: bool,
    /// Host and port of an AI model outside this computer, and the address here where its queries are taken.
    pub ai_server: String,
    pub ai_listen: String,
    /// How many queries it gets at once, and how many tokens of context they may have together. No limit if 0.
    pub ai_queries: u32,
    pub ai_context: u64,
}

impl Config {
    /// Sensible values for a computer: 10 % is kept for people, and at least two cores.
    pub fn for_computer(memory: u64, cpus: u32, gpus: u32) -> Self {
        let pool_memory = memory / 10 * 7;
        Config {
            pool_memory,
            pool_cpus: cpus.saturating_sub((cpus / 10).max(2)).max(1),
            gpus,
            reserve_memory: memory / 10,
            least_free_memory: memory / 10,
            reserve_disk: 20_000_000_000,
            danger_disk: 5_000_000_000,
            log_limit: 1 << 30,
            keep_failed_output: 7.0 * 86400.0,
            keep_logs: 30.0 * 86400.0,
            first_memory: (memory / 16).max(1 << 30).min(pool_memory),
            shares: Vec::new(),
            other_job_memory: pool_memory / 2,
            patience: 600.0,
            danger_memory: memory / 25,
            pause: 60.0,
            tentative: true,
            raise_caps: true,
            ai_server: String::new(),
            ai_listen: "127.0.0.1:9931".into(),
            ai_queries: 1,
            ai_context: 0,
        }
    }

    /// The group whose share a project uses: its own, or that of all others together.
    pub fn group<'a>(&'a self, project: &str) -> Option<&'a str> {
        let inside = |dir: &str| project == dir || project.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'));
        self.shares.iter().map(|(dir, _)| dir.as_str()).filter(|d| inside(d)).max_by_key(|d| d.len())
    }

    fn share(&self, group: Option<&str>) -> f64 {
        let share = match group {
            Some(g) => self.shares.iter().find(|(d, _)| d == g).map_or(0.0, |s| s.1),
            None => 100.0 - self.shares.iter().map(|s| s.1).sum::<f64>(),
        };
        share.max(1.0)
    }

    /// The hard cap of all jobs together on a computer with this much memory. Only what is lent exceeds the pool.
    pub fn most_together(&self, memory: u64) -> u64 {
        if self.tentative { memory.saturating_sub(self.least_free_memory).max(self.pool_memory) } else { self.pool_memory }
    }

    /// The most memory that one job of this project may use.
    pub fn most(&self, project: &str) -> u64 {
        if self.shares.is_empty() || self.group(project).is_some() {
            self.pool_memory
        } else {
            self.other_job_memory.min(self.pool_memory)
        }
    }
}

/// What was measured just now.
#[derive(Clone, Debug, Default)]
pub struct Measured {
    pub memory_available: u64,
    pub disk_free: u64,
    /// Memory that each running attempt uses, by run and item.
    pub used: HashMap<(u64, u32), u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Start {
    pub run: u64,
    pub item: u32,
    pub cap: u64,
    pub tentative: bool,
}

/// A larger cap for a running job.
#[derive(Clone, Debug, PartialEq)]
pub struct Raise {
    pub run: u64,
    pub item: u32,
    pub cap: u64,
    /// The part of it that is not in the pool.
    pub lent: u64,
}

/// Above this use the kernel slows a job down, so much that there are seconds to raise its cap, however fast it is.
pub fn brake(cap: u64) -> u64 {
    cap - (cap / BRAKE).min(BRAKE_MOST)
}

/// Whether a job that holds this much memory, without what the kernel can take back, is at its brake.
pub fn pressed(held: u64, cap: u64) -> bool {
    held >= brake(cap) / 100 * 97
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Reason {
    Memory,
    MemoryOutside,
    Cpus,
    Gpu,
    Disk,
    Recovery,
    Exclusive,
    LargeJob,
    After,
    Jobs,
}

impl Reason {
    pub fn text(self) -> &'static str {
        match self {
            Reason::Memory => "memory",
            Reason::MemoryOutside => "memory used by programs outside Batchli",
            Reason::Cpus => "cpus",
            Reason::Gpu => "gpu",
            Reason::Disk => "disk space",
            Reason::Recovery => "recovery after a shortage of memory",
            Reason::Exclusive => "an exclusive run",
            Reason::LargeJob => "a large job that waits its turn",
            Reason::After => "another run",
            Reason::Jobs => "its own limit -j",
        }
    }
}

#[derive(Debug, Default)]
pub struct Decision {
    pub start: Vec<Start>,
    /// Why each run with waiting items does not start more.
    pub waiting: BTreeMap<u64, Reason>,
}

/// What the scheduler remembers between decisions. Losing it does no harm.
#[derive(Debug, Default)]
pub struct Scheduler {
    usage: HashMap<Option<String>, f64>,
    updated: Option<f64>,
    blocked_since: HashMap<u64, f64>,
    /// When a run that waited too long should start, as predicted when its turn came. It never moves, so that small jobs
    /// cannot put it off again and again.
    promised: HashMap<u64, f64>,
    pause_until: f64,
    /// No tentative starts until then.
    tentative_pause: f64,
}

struct Free {
    memory: u64,
    /// Memory that is really free, minus what running jobs may still claim.
    measured: i128,
    cpus: i64,
    gpus: i64,
    jobs: usize,
    /// Memory for tentative jobs: what the others should not need.
    unused: i128,
}

/// Room kept for one large job. Others may start only if they do not delay it.
struct Reservation {
    start: f64,
    /// What is left beside the large job at that time.
    memory: i128,
    cpus: i64,
    gpus: i64,
}

impl Reservation {
    /// Whether a job of this run can start now. A job without a prediction may only use what the large job leaves.
    fn admits(&mut self, state: &State, run: &Run, cap: u64, now: f64) -> bool {
        if longest(state, run).is_some_and(|d| now + d <= self.start) {
            return true;
        }
        let left = (self.memory - i128::from(cap), self.cpus - i64::from(run.limits.cpus), self.gpus - i64::from(run.limits.gpus));
        if (cap > 0 && left.0 < 0) || left.1 < 0 || left.2 < 0 {
            return false;
        }
        (self.memory, self.cpus, self.gpus) = left;
        true
    }
}

/// A cautious prediction (the 90 % quantile) of how long a job of this run takes.
fn longest(state: &State, run: &Run) -> Option<f64> {
    let learned = state.estimate(run).and_then(|e| e.duration()).map(|(_, high)| high);
    match (learned, run.limits.timeout) {
        (Some(d), Some(t)) => Some(d.min(t)),
        (d, t) => d.or(t),
    }
}

/// What a running job will probably need. Who asked for an amount may need it as file cache, which is not measured: it
/// counts in full. An unknown program counts in full at first, and then as if it would still double its use. A job whose cap
/// was raised has passed what was asked for or learned: it counts as if it would grow by a quarter of its use.
fn claim(state: &State, run: &Run, a: Option<&Attempt>, cap: u64, used: u64, elapsed: f64) -> u64 {
    if a.is_some_and(|a| a.cap > a.first_cap) {
        return run.limits.memory.unwrap_or(0).max(used.saturating_add(used / 4)).min(cap);
    }
    if run.limits.memory.is_some() {
        return cap;
    }
    match state.estimate(run).and_then(|e| e.expected()) {
        Some(learned) => learned.max(used).min(cap),
        None if elapsed >= WATCHED && used > 0 => used.saturating_mul(2).min(cap),
        None => cap,
    }
}

/// The need of an item that may start tentatively: it can be repeated, and is not known to be long. Without a history, or
/// with an amount that was asked for, its whole cap must be unused. After it had to go once, it waits for a place of its
/// own.
fn tentative_need(state: &State, run: &Run, item: u32, cap: u64) -> Option<u64> {
    let entry = &run.entries[item as usize];
    let went = entry.last.as_ref().is_some_and(|l| l.cause == Cause::NeedsRoom);
    let long = longest(state, run).is_some_and(|d| d > TENTATIVE_LONGEST);
    if !run.restartable() || run.limits.exclusive || run.limits.gpus > 0 || went || long || entry.cap.is_some() {
        return None;
    }
    let learned = state.estimate(run).filter(|_| run.limits.memory.is_none()).and_then(|e| e.expected());
    Some(learned.map_or(cap, |need| need.min(cap)))
}

/// The cap of the next attempt of an item.
pub fn cap(state: &State, config: &Config, run: &Run, item: u32) -> u64 {
    let most = config.most(&run.project);
    if let Some(memory) = run.limits.memory {
        // An explicit size counts, until a kill has shown that it is too small.
        return run.entries[item as usize].cap.unwrap_or(0).max(memory).min(most);
    }
    let learned = state.estimate(run).and_then(|e| e.cap()).unwrap_or(config.first_memory);
    learned.max(run.entries[item as usize].cap.unwrap_or(0)).min(most)
}

impl Scheduler {
    /// The share of the pool that a running job occupies: the largest of its resources.
    fn size(config: &Config, cap: u64, cpus: u32) -> f64 {
        (cap as f64 / config.pool_memory.max(1) as f64).max(f64::from(cpus) / f64::from(config.pool_cpus.max(1)))
    }

    fn occupied(state: &State, config: &Config) -> HashMap<u64, f64> {
        let of = |r: &Run| r.running().filter_map(|i| r.attempt(i)).map(|a| Self::size(config, a.cap, r.limits.cpus)).sum();
        state.active().map(|r| (r.id, of(r))).collect()
    }

    fn remember(&mut self, state: &State, config: &Config, occupied: &HashMap<u64, f64>, now: f64) {
        let elapsed = (now - self.updated.unwrap_or(now)).max(0.0);
        self.updated = Some(now);
        let keep = (-elapsed / USAGE_TIME).exp();
        self.usage.values_mut().for_each(|u| *u *= keep);
        for (id, size) in occupied {
            let group = config.group(&state.runs[id].project).map(str::to_string);
            *self.usage.entry(group).or_insert(0.0) += (1.0 - keep) * size;
        }
    }

    /// What is left beside the running jobs.
    fn free(&self, state: &State, config: &Config, measured: &Measured, now: f64) -> Free {
        let mut free = Free {
            memory: config.pool_memory,
            measured: i128::from(measured.memory_available) - i128::from(config.reserve_memory),
            cpus: i64::from(config.pool_cpus),
            gpus: i64::from(config.gpus),
            jobs: 0,
            unused: 0,
        };
        let mut growth = 0;
        for run in state.active() {
            for item in run.running() {
                let (cap, granted, started) = run.attempt(item).map_or((0, 0, now), |a| (a.cap, a.granted(), a.started));
                let used = measured.used.get(&(run.id, item)).copied().unwrap_or(0);
                let claim = claim(state, run, run.attempt(item), cap, used, now - started);
                growth += i128::from(claim.saturating_sub(used));
                free.memory = free.memory.saturating_sub(granted);
                // What was lent takes nothing from the others: the job goes when they need its memory.
                free.measured += i128::from(used.min(cap)) - i128::from(granted);
                free.cpus -= i64::from(run.limits.cpus);
                free.gpus -= i64::from(run.limits.gpus);
                free.jobs += 1;
            }
        }

        // What the computer has left, after all have grown as expected. The pool does not matter here.
        let margin = (config.pool_memory as f64 * TENTATIVE_MARGIN) as i128;
        free.unused = i128::from(measured.memory_available) - i128::from(config.least_free_memory) - margin - growth;
        if !config.tentative || now < self.tentative_pause {
            free.unused = 0;
        }
        free
    }

    /// Larger caps for jobs that are at their brake. Twice the cap, as after a kill, or else at least a quarter more. It is
    /// a part of the pool if there is room. Otherwise it is lent, and the job becomes one of those that go when memory is
    /// short: without it, the job would end now. The oldest come first, because they have the most to lose.
    pub fn raise(&self, state: &State, config: &Config, measured: &Measured, pressed: &[(u64, u32)], now: f64) -> Vec<Raise> {
        if !config.raise_caps || now < self.pause_until {
            return Vec::new();
        }
        let mut free = self.free(state, config, measured, now);
        let found = |&(run, item): &(u64, u32)| state.runs.get(&run).and_then(|r| Some((r, item, r.attempt(item)?)));
        let mut jobs: Vec<_> = pressed.iter().filter_map(found).collect();
        jobs.sort_by(|a, b| a.2.started.total_cmp(&b.2.started).then(a.0.id.cmp(&b.0.id)).then(a.1.cmp(&b.1)));
        let mut out = Vec::new();
        for (run, item, a) in jobs {
            let most = config.most(&run.project);
            let largest = state.estimate(run).map_or(0, |e| e.largest());
            let wanted = larger_cap(a.cap, largest, most);
            let used = measured.used.get(&(run.id, item)).copied().unwrap_or(0);
            let claimed = claim(state, run, Some(a), a.cap, used, now - a.started);
            for cap in [wanted, (a.cap + a.cap / 4).min(wanted)] {
                if cap <= a.cap {
                    continue;
                }
                let more = cap - a.cap;
                let guaranteed = a.lent == 0 && more <= free.memory && i128::from(more) <= free.measured;
                if !guaranteed && i128::from(cap - claimed) > free.unused {
                    continue;
                }
                if guaranteed {
                    free.memory -= more;
                    free.measured -= i128::from(more);
                }
                free.unused -= i128::from(cap - claimed);
                out.push(Raise { run: run.id, item, cap, lent: if guaranteed { 0 } else { a.lent + more } });
                break;
            }
        }
        out
    }

    pub fn decide(&mut self, state: &State, config: &Config, measured: &Measured, now: f64) -> Decision {
        let mut occupied = Self::occupied(state, config);
        self.remember(state, config, &occupied, now);
        let mut decision = Decision::default();
        let mut started: HashMap<u64, u32> = HashMap::new();
        let mut free = self.free(state, config, measured, now);
        let exclusive_runs = state.active().any(|r| r.limits.exclusive && r.running().len() > 0);

        let mut candidates: Vec<&Run> = Vec::new();
        for run in state.active().filter(|r| r.hold.is_none() && r.waiting() > 0) {
            if state.may_start(run) {
                candidates.push(run);
            } else {
                decision.waiting.insert(run.id, Reason::After);
            }
        }
        self.blocked_since.retain(|id, _| candidates.iter().any(|r| r.id == *id));
        let waits = &self.blocked_since;
        self.promised.retain(|id, _| waits.contains_key(id));
        let everything = if measured.disk_free < config.reserve_disk {
            Some(Reason::Disk)
        } else if now < self.pause_until {
            Some(Reason::Recovery)
        } else if exclusive_runs {
            Some(Reason::Exclusive)
        } else {
            None
        };
        if let Some(reason) = everything {
            decision.waiting.extend(candidates.iter().map(|r| (r.id, reason)));
            return decision;
        }

        // Items not yet taken in this decision, in the order of each run.
        let mut queues: HashMap<u64, std::vec::IntoIter<u32>> = HashMap::new();
        let mut first: HashMap<u64, u32> = HashMap::new();
        for run in &candidates {
            let mut queue = run.next_items(config.pool_cpus as usize + 1).into_iter();
            if let Some(item) = queue.next() {
                first.insert(run.id, item);
            }
            queues.insert(run.id, queue);
        }

        let mut reservation: Option<Reservation> = None;
        while !candidates.is_empty() {
            // A run that has waited too long goes first, and what passes it may not delay it.
            let patient = |r: &&Run| self.blocked_since.get(&r.id).is_some_and(|&t| now - t >= config.patience);
            // Before it goes what a person has promoted, the latest first.
            let promoted = candidates.iter().filter_map(|r| Some((r.promoted?, r.id))).max_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
            let overdue = promoted.map(|(_, id)| id).or_else(|| {
                let waited = candidates.iter().filter(|r| patient(r));
                let first = waited.min_by(|a, b| self.blocked_since[&a.id].total_cmp(&self.blocked_since[&b.id]).then(a.id.cmp(&b.id)));
                first.map(|r| r.id)
            });
            let chosen = match overdue {
                Some(id) => candidates.iter().position(|r| r.id == id).unwrap_or(0),
                None => self.best(state, config, &candidates, &occupied),
            };
            let run = candidates[chosen];
            let item = first[&run.id];
            let cap = cap(state, config, run, item);
            let running = run.running().len() + started.get(&run.id).copied().unwrap_or(0) as usize;
            let reason = if run.limits.jobs.is_some_and(|j| running >= j as usize) {
                Some(Reason::Jobs)
            } else {
                Self::obstacle(&free, run, cap)
            };
            let refused = |r: &mut Reservation| !r.admits(state, run, cap, now);
            let reason = reason.or_else(|| reservation.as_mut().is_some_and(refused).then_some(Reason::LargeJob));
            // Only for want of memory, and without a delay for the large job that waits.
            let need = tentative_need(state, run, item, cap).filter(|n| i128::from(*n) <= free.unused);
            let short = matches!(reason, Some(Reason::Memory | Reason::MemoryOutside | Reason::LargeJob)) && need.is_some();
            let tentative = short && reservation.as_mut().is_none_or(|r| r.admits(state, run, 0, now));
            let Some(reason) = reason.filter(|_| !tentative) else {
                decision.start.push(Start { run: run.id, item, cap, tentative });
                self.blocked_since.remove(&run.id);
                self.promised.remove(&run.id);
                *started.entry(run.id).or_insert(0) += 1;
                *occupied.entry(run.id).or_insert(0.0) += Self::size(config, cap, run.limits.cpus);
                if !tentative {
                    free.memory -= cap;
                    free.measured -= i128::from(cap);
                }
                free.unused -= i128::from(need.unwrap_or_else(|| claim(state, run, None, cap, 0, 0.0)));
                free.cpus -= i64::from(run.limits.cpus);
                free.gpus -= i64::from(run.limits.gpus);
                free.jobs += 1;
                if run.limits.exclusive {
                    candidates.iter().filter(|r| r.id != run.id || run.waiting() > 1).for_each(|r| {
                        decision.waiting.insert(r.id, Reason::Exclusive);
                    });
                    return decision;
                }
                match queues.get_mut(&run.id).and_then(Iterator::next) {
                    Some(item) => drop(first.insert(run.id, item)),
                    None => drop(candidates.remove(chosen)),
                }
                continue;
            };
            decision.waiting.insert(run.id, reason);
            candidates.remove(chosen);
            // Its own limit, or memory taken by others, is not a matter of turns: waiting for our jobs would not help.
            // A run that has jobs running gets its turns; otherwise a flood of long jobs would pass the shares.
            // Both do not hold for what a person has promoted: it gets all that becomes free, as long as jobs run.
            let turn = run.promoted.is_some() || (running == 0 && reason != Reason::MemoryOutside);
            let ours = turn && reason != Reason::Jobs && free.jobs > 0;
            if !ours {
                self.blocked_since.remove(&run.id);
                self.promised.remove(&run.id);
            } else if reservation.is_none() || reason == Reason::Exclusive {
                self.blocked_since.entry(run.id).or_insert(now);
                if overdue.is_some() && reason != Reason::Exclusive {
                    reservation = Some(self.reserve(state, &free, run, cap, now));
                } else if reason == Reason::Exclusive {
                    // An exclusive run needs an empty computer, so it cannot wait for a gap.
                    for other in &candidates {
                        decision.waiting.insert(other.id, Reason::LargeJob);
                    }
                    return decision;
                }
            }
        }
        decision
    }

    /// Keep room for a large job, at the time when enough of the running jobs should have ended.
    fn reserve(&mut self, state: &State, free: &Free, run: &Run, cap: u64, now: f64) -> Reservation {
        let mut ends: Vec<(f64, u64, &Limits)> = Vec::new();
        for r in state.active() {
            let predicted = longest(state, r);
            for a in r.running().filter_map(|i| r.attempt(i)) {
                let elapsed = (now - a.started).max(0.0);
                // Without a prediction, or after it has passed: run times are heavy-tailed, so expect as long again.
                let left = predicted.map(|d| d - elapsed).filter(|l| *l > 0.0).unwrap_or(elapsed.max(UNKNOWN));
                ends.push((now + left, a.granted(), &r.limits));
            }
        }
        ends.sort_by(|a, b| a.0.total_cmp(&b.0));
        // Only what a person has promoted also waits for memory used outside. For all others this would leave too much idle.
        let memory = i128::from(free.memory).min(if run.promoted.is_some() { free.measured } else { i128::MAX });
        let mut left = Reservation {
            start: now,
            memory: memory - i128::from(cap),
            cpus: free.cpus - i64::from(run.limits.cpus),
            gpus: free.gpus - i64::from(run.limits.gpus),
        };
        let promised = self.promised.get(&run.id).copied();
        for (end, cap, limits) in ends {
            let fits = left.memory >= 0 && left.cpus >= 0 && left.gpus >= 0;
            if promised.map_or(fits && end > left.start, |p| end > p) {
                break;
            }
            left.start = end;
            left.memory += i128::from(cap);
            left.cpus += i64::from(limits.cpus);
            left.gpus += i64::from(limits.gpus);
        }
        left.start = *self.promised.entry(run.id).or_insert(left.start);
        left
    }

    fn obstacle(free: &Free, run: &Run, cap: u64) -> Option<Reason> {
        if run.limits.exclusive && free.jobs > 0 {
            Some(Reason::Exclusive)
        } else if i64::from(run.limits.gpus) > free.gpus {
            Some(Reason::Gpu)
        } else if i64::from(run.limits.cpus) > free.cpus {
            Some(Reason::Cpus)
        } else if cap > free.memory {
            Some(Reason::Memory)
        } else if i128::from(cap) > free.measured {
            Some(Reason::MemoryOutside)
        } else {
            None
        }
    }

    /// The order of work (DESIGN.md, 6.3): project shares, then submitters, then experiments, then generations.
    fn best(&self, state: &State, config: &Config, candidates: &[&Run], occupied: &HashMap<u64, f64>) -> usize {
        let sum = |keep: &dyn Fn(&Run) -> bool| -> f64 {
            // Sorted, so that rounding does not depend on the order of a hash table.
            let mut sizes: Vec<f64> = occupied.iter().filter(|(id, _)| keep(&state.runs[id])).map(|(_, s)| *s).collect();
            sizes.sort_by(f64::total_cmp);
            sizes.iter().sum()
        };
        let score = |run: &Run| -> [f64; 5] {
            let group = config.group(&run.project);
            let usage = self.usage.get(&group.map(str::to_string)).copied().unwrap_or(0.0);
            let now = sum(&|r| config.group(&r.project) == group);
            let mine = |r: &Run| r.project == run.project && r.submitter == run.submitter;
            // The submitter's newest experiment gets half, and the others divide the rest.
            let mut names: BTreeMap<&str, u64> = BTreeMap::new();
            for r in candidates.iter().filter(|r| mine(r)) {
                let newest = names.entry(&r.name).or_insert(0);
                *newest = (*newest).max(r.id);
            }
            let is_newest = names.values().max() == names.get(run.name.as_str());
            let weight = match names.len() {
                0 | 1 => 1.0,
                _ if is_newest => 0.5,
                n => 0.5 / (n - 1) as f64,
            };
            let age = state.newest(&run.project, &run.name).map_or(0, |n| n.generation - run.generation);
            [
                (usage + now) / config.share(group),
                sum(&|r| r.project == run.project),
                sum(&mine),
                sum(&|r| mine(r) && r.name == run.name) / weight,
                sum(&|r| r.id == run.id) * 2f64.powi(age.min(60) as i32),
            ]
        };
        let compare = |a: &[f64; 5], b: &[f64; 5]| {
            // Nearly equal counts as equal, so that rounding never decides.
            let differ = |x: f64, y: f64| (x - y).abs() > 1e-9;
            a.iter().zip(b).find(|(x, y)| differ(**x, **y)).map_or(Ordering::Equal, |(x, y)| x.total_cmp(y))
        };
        let scores: Vec<[f64; 5]> = candidates.iter().map(|r| score(r)).collect();
        // Among equals, the newest question first.
        let mut best = 0;
        for i in 1..candidates.len() {
            let order = compare(&scores[i], &scores[best]).then(candidates[best].id.cmp(&candidates[i].id));
            if order == Ordering::Less {
                best = i;
            }
        }
        best
    }

    /// When memory is short: the job to end now, if any. Then nothing starts for a while.
    pub fn relieve(&mut self, state: &State, config: &Config, measured: &Measured, now: f64) -> Option<(u64, u32)> {
        if measured.memory_available >= config.danger_memory {
            return None;
        }
        self.pause_until = now + config.pause;
        self.victims(state, config).into_iter().next()
    }

    /// No tentative starts for a while: some had to end.
    pub fn pause_tentative(&mut self, config: &Config, now: f64) {
        self.tentative_pause = now + config.pause;
    }

    /// Tentative jobs, and those with a lent part, that must end now, because too little is left beside what the others use and what was asked for.
    /// `ending` tells which jobs are on their way out already. The youngest go first: they lose the least.
    pub fn retreat(&mut self, state: &State, config: &Config, measured: &Measured, ending: &dyn Fn(u64, u32) -> bool, now: f64) -> Vec<(u64, u32)> {
        let mut available = i128::from(measured.memory_available);
        let mut tentative: Vec<(f64, u64, u32, i128)> = Vec::new();
        for run in state.active() {
            for item in run.running() {
                let Some(a) = run.attempt(item) else { continue };
                let used = measured.used.get(&(run.id, item)).copied().unwrap_or(0);
                if ending(run.id, item) {
                    available += i128::from(used);
                    continue;
                }
                // What was asked for is kept, because file cache in it counts as available.
                // A raised cap is more than that, and nobody asked for the difference.
                let kept = run.limits.memory.map_or(0, |_| a.first_cap).max(used);
                available -= i128::from(kept - used);
                if a.lent > 0 {
                    tentative.push((a.started, run.id, item, i128::from(kept)));
                }
            }
        }
        let mut missing = i128::from(config.least_free_memory) - available;
        if missing <= 0 || tentative.is_empty() {
            return Vec::new();
        }
        self.pause_tentative(config, now);
        tentative.sort_by(|a, b| b.0.total_cmp(&a.0).then(b.1.cmp(&a.1)).then(b.2.cmp(&a.2)));
        let mut out = Vec::new();
        for (_, run, item, used) in tentative {
            if missing <= 0 {
                break;
            }
            missing -= used;
            out.push((run, item));
        }
        out
    }

    /// Restartable jobs in the order in which they are ended (DESIGN.md, 5.7).
    pub fn victims(&self, state: &State, config: &Config) -> Vec<(u64, u32)> {
        let occupied = Self::occupied(state, config);
        let mut jobs: Vec<(f64, u32, f64, u64, u32)> = Vec::new();
        let tentative = |run: u64, item: u32| state.runs[&run].attempt(item).is_some_and(|a| a.lent > 0);
        for run in state.active().filter(|r| r.restartable()) {
            let group = config.group(&run.project);
            let use_of_group: f64 =
                occupied.iter().filter(|(id, _)| config.group(&state.runs[id].project) == group).map(|(_, s)| *s).sum();
            let over = use_of_group / config.share(group);
            let age = state.newest(&run.project, &run.name).map_or(0, |n| n.generation - run.generation);
            for item in run.running() {
                let started = run.attempt(item).map_or(0.0, |a| a.started);
                jobs.push((over, age, started, run.id, item));
            }
        }
        // Tentative ones first, then most over its share, then the oldest generation, then the least work lost.
        jobs.sort_by(|a, b| {
            let over = if (a.0 - b.0).abs() > 1e-9 { b.0.total_cmp(&a.0) } else { Ordering::Equal };
            tentative(b.3, b.4).cmp(&tentative(a.3, a.4)).then(over).then(b.1.cmp(&a.1)).then(b.2.total_cmp(&a.2)).then(b.3.cmp(&a.3)).then(b.4.cmp(&a.4))
        });
        jobs.into_iter().map(|j| (j.3, j.4)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{Ended, Event, Submission};
    use crate::outcome::Cause;
    use crate::random::Random;
    use crate::state::testing::*;

    fn config() -> Config {
        Config { shares: vec![("/precious".into(), 90.0)], first_memory: G, ..Config::for_computer(100 * G, 32, 1) }
    }
    fn without_tentative() -> Config {
        Config { tentative: false, ..config() }
    }
    fn plenty() -> Measured {
        Measured { memory_available: 100 * G, disk_free: 1 << 40, used: HashMap::new() }
    }
    fn add(s: &mut State, project: &str, name: &str, items: usize) -> u64 {
        add_with(s, project, name, items, |_| {})
    }
    fn add_with(s: &mut State, project: &str, name: &str, items: usize, change: impl FnOnce(&mut Submission)) -> u64 {
        let mut sub = submission(s, project, name, items);
        change(&mut sub);
        submit(s, sub)
    }
    fn carry_out(s: &mut State, d: &Decision) {
        for x in &d.start {
            start(s, x.run, x.item, x.cap);
        }
    }
    fn count(d: &Decision, run: u64) -> usize {
        d.start.iter().filter(|x| x.run == run).count()
    }

    #[test]
    fn a_computer_keeps_a_reserve() {
        let c = Config::for_computer(100 * G, 32, 1);
        assert_eq!(c.pool_cpus, 29);
        assert!(c.pool_memory + c.reserve_memory < 100 * G);
        let small = Config::for_computer(2 * G, 2, 0);
        assert!(small.pool_cpus == 1 && small.first_memory <= small.pool_memory);
    }

    #[test]
    fn nothing_to_do() {
        let d = Scheduler::default().decide(&State::default(), &config(), &plenty(), 0.0);
        assert!(d.start.is_empty() && d.waiting.is_empty());
    }

    #[test]
    fn cpus_limit_the_number_of_jobs() {
        let mut s = State::default();
        let id = add(&mut s, "/precious", "x", 100);
        let d = Scheduler::default().decide(&s, &config(), &plenty(), 0.0);
        assert_eq!(d.start.len(), 29);
        assert_eq!(d.waiting[&id], Reason::Cpus);
        let mut items: Vec<u32> = d.start.iter().map(|x| x.item).collect();
        items.sort();
        items.dedup();
        assert_eq!(items.len(), 29, "no item twice");
    }

    #[test]
    fn caps_together_fit_in_the_pool() {
        let mut s = State::default();
        let id = add_with(&mut s, "/precious", "x", 100, |x| x.limits.memory = Some(20 * G));
        let d = Scheduler::default().decide(&s, &without_tentative(), &plenty(), 0.0);
        assert_eq!(d.start.len(), 3);
        assert_eq!(d.waiting[&id], Reason::Memory);
    }

    #[test]
    fn memory_used_outside_counts() {
        let mut s = State::default();
        let id = add_with(&mut s, "/precious", "x", 100, |x| x.limits.memory = Some(20 * G));
        let measured = Measured { memory_available: 35 * G, ..plenty() };
        let d = Scheduler::default().decide(&s, &config(), &measured, 0.0);
        assert_eq!(d.start.len(), 1, "35 available, 10 reserved");
        assert_eq!(d.waiting[&id], Reason::MemoryOutside);
    }

    #[test]
    fn memory_that_running_jobs_may_still_claim_counts() {
        let mut s = State::default();
        let id = add_with(&mut s, "/precious", "x", 3, |x| x.limits.memory = Some(20 * G));
        start(&mut s, id, 0, 20 * G);
        let mut measured = Measured { memory_available: 45 * G, ..plenty() };
        assert_eq!(Scheduler::default().decide(&s, &config(), &measured, 0.0).start.len(), 0);
        measured.used.insert((id, 0), 19 * G);
        assert_eq!(Scheduler::default().decide(&s, &config(), &measured, 0.0).start.len(), 1);
    }

    #[test]
    fn the_limits_of_a_run() {
        let mut s = State::default();
        let id = add_with(&mut s, "/precious", "x", 100, |x| x.limits.jobs = Some(4));
        let mut scheduler = Scheduler::default();
        let d = scheduler.decide(&s, &config(), &plenty(), 0.0);
        assert_eq!((d.start.len(), d.waiting[&id]), (4, Reason::Jobs));
        carry_out(&mut s, &d);
        assert!(scheduler.decide(&s, &config(), &plenty(), 1.0).start.is_empty());
    }

    #[test]
    fn one_gpu_job_at_a_time() {
        let mut s = State::default();
        let id = add_with(&mut s, "/precious", "x", 5, |x| x.limits.gpus = 1);
        let other = add(&mut s, "/precious", "y", 2);
        let d = Scheduler::default().decide(&s, &config(), &plenty(), 0.0);
        assert_eq!((count(&d, id), count(&d, other), d.waiting[&id]), (1, 2, Reason::Gpu));
    }

    #[test]
    fn a_full_disk_stops_everything() {
        let mut s = State::default();
        let id = add(&mut s, "/precious", "x", 5);
        let d = Scheduler::default().decide(&s, &config(), &Measured { disk_free: 1, ..plenty() }, 0.0);
        assert!(d.start.is_empty());
        assert_eq!(d.waiting[&id], Reason::Disk);
    }

    #[test]
    fn held_and_dependent_runs_wait() {
        let mut s = State::default();
        let a = add(&mut s, "/precious", "a", 1);
        let b = add_with(&mut s, "/precious", "b", 1, |x| x.after = vec![a]);
        let c = add(&mut s, "/precious", "c", 1);
        s.apply(&Event::Held { run: c, kill: false, by: "x".into(), reason: String::new(), time: 0.0 }).unwrap();
        let d = Scheduler::default().decide(&s, &config(), &plenty(), 0.0);
        assert_eq!(d.start.iter().map(|x| x.run).collect::<Vec<_>>(), [a]);
        assert_eq!(d.waiting[&b], Reason::After);
        carry_out(&mut s, &d);
        end(&mut s, a, 0, Cause::Ok);
        assert_eq!(count(&Scheduler::default().decide(&s, &config(), &plenty(), 1.0), b), 1);
    }

    #[test]
    fn the_precious_project_gets_its_share() {
        let mut s = State::default();
        let p = add(&mut s, "/precious", "x", 1000);
        let o = add(&mut s, "/other", "y", 1000);
        let d = Scheduler::default().decide(&s, &config(), &plenty(), 0.0);
        assert_eq!(count(&d, p) + count(&d, o), 29);
        assert!((25..=27).contains(&count(&d, p)), "{}", count(&d, p));
    }

    #[test]
    fn subdirectories_belong_to_the_project() {
        let c = config();
        assert_eq!(c.group("/precious/sub"), Some("/precious"));
        assert_eq!(c.group("/precious2"), None);
        assert_eq!(c.most("/precious/sub"), c.pool_memory);
        assert_eq!(c.most("/x"), c.other_job_memory);
        assert_eq!(Config { shares: vec![], ..c }.most("/x"), config().pool_memory);
    }

    #[test]
    fn an_unused_share_is_lent() {
        let mut s = State::default();
        let o = add(&mut s, "/other", "y", 1000);
        assert_eq!(count(&Scheduler::default().decide(&s, &config(), &plenty(), 0.0), o), 29);
    }

    #[test]
    fn other_projects_divide_their_share() {
        let mut s = State::default();
        let a = add(&mut s, "/a", "x", 100);
        let b = add(&mut s, "/b", "x", 100);
        let d = Scheduler::default().decide(&s, &config(), &plenty(), 0.0);
        assert!(count(&d, a).abs_diff(count(&d, b)) <= 1);
    }

    #[test]
    fn submitters_of_a_project_are_equal() {
        let mut s = State::default();
        let many: Vec<u64> = (0..5).map(|i| add(&mut s, "/precious", &format!("m{i}"), 100)).collect();
        let one = add_with(&mut s, "/precious", "other", 100, |x| x.submitter = "agent:2".into());
        let d = Scheduler::default().decide(&s, &config(), &plenty(), 0.0);
        let flood: usize = many.iter().map(|&id| count(&d, id)).sum();
        assert!(flood.abs_diff(count(&d, one)) <= 1, "{flood} against {}", count(&d, one));
    }

    #[test]
    fn the_newest_experiment_gets_half() {
        let mut s = State::default();
        let old: Vec<u64> = (0..3).map(|i| add(&mut s, "/precious", &format!("x{i}"), 100)).collect();
        let new = add(&mut s, "/precious", "new", 100);
        let d = Scheduler::default().decide(&s, &config(), &plenty(), 0.0);
        assert!((13..=16).contains(&count(&d, new)), "{}", count(&d, new));
        assert!(old.iter().all(|&id| (3..=6).contains(&count(&d, id))));
    }

    #[test]
    fn older_generations_fade() {
        let mut s = State::default();
        let ids: Vec<u64> = (0..3).map(|_| add(&mut s, "/precious", "x", 100)).collect();
        let d = Scheduler::default().decide(&s, &config(), &plenty(), 0.0);
        let got: Vec<usize> = ids.iter().map(|&id| count(&d, id)).collect();
        assert!(got[2] >= 15 && got[1] >= 7 && got[0] >= 3 && got[2] > got[1] && got[1] > got[0], "{got:?}");
    }

    #[test]
    fn a_flood_of_long_jobs_does_not_pass_the_precious_project() {
        let mut s = State::default();
        let flood = add_with(&mut s, "/other", "flood", 1000, |x| x.limits.memory = Some(10 * G));
        let mut scheduler = Scheduler::default();
        let d = scheduler.decide(&s, &without_tentative(), &plenty(), 0.0);
        assert_eq!(count(&d, flood), 7);
        carry_out(&mut s, &d);
        let precious = add_with(&mut s, "/precious", "x", 1000, |x| x.limits.memory = Some(10 * G));
        scheduler.decide(&s, &without_tentative(), &plenty(), 10.0);
        // The jobs of the flood last longer than the patience. Each place that they leave goes to the precious project.
        for (i, start) in d.start.iter().take(5).enumerate() {
            end(&mut s, flood, start.item, Cause::Ok);
            let next = scheduler.decide(&s, &without_tentative(), &plenty(), 2000.0 * (i + 1) as f64);
            assert_eq!((count(&next, precious), count(&next, flood)), (1, 0), "place {i}");
            carry_out(&mut s, &next);
        }
    }

    #[test]
    fn small_jobs_fill_the_gap_until_patience_ends() {
        let mut s = State::default();
        let small = add_with(&mut s, "/precious", "small", 1000, |x| x.limits.memory = Some(10 * G));
        let mut scheduler = Scheduler::default();
        let d = scheduler.decide(&s, &without_tentative(), &plenty(), 0.0);
        assert_eq!(count(&d, small), 7, "70 of the pool's GiB");
        carry_out(&mut s, &d);
        let big = add_with(&mut s, "/precious", "big", 1, |x| x.limits.memory = Some(65 * G));
        // One small job ends: at first another small one takes its place.
        end(&mut s, small, d.start[0].item, Cause::Ok);
        let d2 = scheduler.decide(&s, &without_tentative(), &plenty(), 10.0);
        assert_eq!((count(&d2, small), d2.waiting[&big]), (1, Reason::Memory));
        carry_out(&mut s, &d2);
        // After the patience, the computer empties for the large job: the small ones would take too long.
        end(&mut s, small, d.start[1].item, Cause::Ok);
        for _ in 0..40 {
            learn(&mut s, "/precious", "small", 5000.0);
        }
        let d3 = scheduler.decide(&s, &without_tentative(), &plenty(), 2900.0);
        assert!(d3.start.is_empty());
        assert_eq!(d3.waiting[&small], Reason::LargeJob);
        for item in s.runs[&small].running().collect::<Vec<_>>() {
            end(&mut s, small, item, Cause::Ok);
        }
        assert_eq!(count(&scheduler.decide(&s, &without_tentative(), &plenty(), 3000.0), big), 1);
    }

    /// One more finished job of a program, which teaches how long it takes.
    fn learn(s: &mut State, project: &str, name: &str, seconds: f64) {
        let id = add(s, project, name, 1);
        start(s, id, 0, G);
        let e = Ended { elapsed: seconds, ..ended(s, id, 0, Cause::Ok) };
        s.apply(&Event::Ended(Box::new(e))).unwrap();
    }

    /// Six jobs of 10 GiB and about 1000 s run since time 2000, and a job of 60 GiB has waited too long at 2100.
    fn a_large_job_waits() -> (State, Scheduler, u64, u64) {
        let mut s = State::default();
        for (name, seconds) in [("long", 1000.0), ("short", 10.0)] {
            // Each program has its own arguments, and so its own history.
            (0..40).for_each(|_| learn(&mut s, &format!("/precious/{name}"), name, seconds));
        }
        let long = add_with(&mut s, "/precious/long", "long", 6, |x| x.limits.memory = Some(10 * G));
        for i in 0..6 {
            start(&mut s, long, i, 10 * G);
        }
        let big = add_with(&mut s, "/precious/big", "big", 1, |x| x.limits.memory = Some(60 * G));
        let mut scheduler = Scheduler::default();
        assert_eq!(scheduler.decide(&s, &config(), &plenty(), 1400.0).waiting[&big], Reason::Memory);
        (s, scheduler, long, big)
    }

    #[test]
    fn only_jobs_that_end_in_time_pass_a_large_one() {
        let of = |project: &str, name: &str, timeout: Option<f64>| {
            let (mut s, mut scheduler, _, big) = a_large_job_waits();
            // 10 GiB are free now and beside the large job later. A first job takes that room of later, but not of now.
            let beside = add_with(&mut s, "/precious/beside", "beside", 1, |x| {
                x.limits.memory = Some(5 * G);
                x.limits.timeout = Some(1e6);
            });
            assert_eq!(count(&scheduler.decide(&s, &without_tentative(), &plenty(), 2100.0), beside), 1);
            start(&mut s, beside, 0, 5 * G);
            let more = add_with(&mut s, "/precious/beside", "more", 1, |x| x.limits.memory = Some(4 * G));
            let id = add_with(&mut s, project, name, 1, |x| {
                x.limits.memory = Some(4 * G);
                x.limits.timeout = timeout;
            });
            // The large job itself becomes larger, so that nothing is left beside it.
            s.runs.get_mut(&big).unwrap().limits.memory = Some(65 * G);
            let d = scheduler.decide(&s, &without_tentative(), &plenty(), 2110.0);
            assert_eq!((count(&d, big), count(&d, more)), (0, 0));
            count(&d, id)
        };
        assert_eq!(of("/precious/short", "short", None), 1, "learned");
        assert_eq!(of("/precious/new", "new", None), 0, "unknown");
        assert_eq!(of("/precious/new", "new", Some(100.0)), 1, "a timeout is a prediction");
        assert_eq!(of("/precious/new", "new", Some(1e6)), 0);
        assert_eq!(of("/precious/long", "long2", None), 0, "about as long as the wait, or longer");
    }

    #[test]
    fn long_jobs_may_use_what_a_large_one_leaves() {
        let (mut s, mut scheduler, _, _) = a_large_job_waits();
        let small = add_with(&mut s, "/precious/new", "new", 20, |x| x.limits.memory = Some(G));
        let large = add_with(&mut s, "/precious/more", "more", 1, |x| x.limits.memory = Some(11 * G));
        let d = scheduler.decide(&s, &without_tentative(), &plenty(), 2100.0);
        assert_eq!(count(&d, small), 10, "70 - 60 GiB");
        assert_eq!(count(&d, large), 0);
        carry_out(&mut s, &d);
        assert_eq!(count(&scheduler.decide(&s, &without_tentative(), &plenty(), 2110.0), small), 0, "the room is used only once");
    }

    /// A job holds nearly the whole pool and uses little of it. Its program is known, and so is that of `x`, which needs
    /// 1 GiB with a cap of 1.2 GiB and takes about 10 s.
    fn granted_but_unused() -> (State, Measured, u64) {
        let mut s = State::default();
        for (project, peak) in [("/precious/hog", 20 * G), ("/precious/x", G)] {
            for _ in 0..20 {
                let id = add(&mut s, project, "learn", 1);
                start(&mut s, id, 0, 64 * G);
                let e = Ended { peak, ..ended(&s, id, 0, Cause::Ok) };
                s.apply(&Event::Ended(Box::new(e))).unwrap();
            }
        }
        let hog = add(&mut s, "/precious/hog", "hog", 1);
        start(&mut s, hog, 0, 70 * G);
        let measured = Measured { used: HashMap::from([((hog, 0), 5 * G)]), ..plenty() };
        (s, measured, hog)
    }
    fn carry_out_all(s: &mut State, d: &Decision, time: f64) {
        for x in &d.start {
            let attempt = s.runs[&x.run].entries[x.item as usize].attempts + 1;
            let e = Event::Started { run: x.run, item: x.item, attempt, time, cap: x.cap, boot: "b".into(), tentative: x.tentative };
            s.apply(&e).unwrap();
        }
    }
    const NOBODY: &dyn Fn(u64, u32) -> bool = &|_, _| false;

    #[test]
    fn unused_memory_is_lent() {
        let (mut s, m, _) = granted_but_unused();
        let id = add(&mut s, "/precious/x", "x", 100);
        let wide = Config { pool_cpus: 1000, ..config() };
        let d = Scheduler::default().decide(&s, &wide, &m, 10.0);
        // 100 GiB, minus 10 that stay free, 3.5 of margin and 15 of growth. This exceeds the pool of 70 GiB.
        assert!(d.start.iter().all(|x| x.run == id && x.tentative && x.cap > G));
        assert_eq!((d.start.len(), d.waiting[&id]), (71, Reason::Memory));
        assert_eq!(Scheduler::default().decide(&s, &config(), &m, 10.0).start.len(), 28, "threads are never lent");
        let off = Config { tentative: false, ..config() };
        assert_eq!(Scheduler::default().decide(&s, &off, &m, 10.0).start, []);
        // The computer itself is short: what is left is enough for 3 jobs.
        let tight = Measured { memory_available: 30 * G + G / 2 + G, ..m };
        assert_eq!(Scheduler::default().decide(&s, &wide, &tight, 10.0).start.len(), 3);
    }

    #[test]
    fn only_suitable_jobs_are_tentative() {
        let of = |change: &dyn Fn(&mut Submission), project: &str| {
            let (mut s, mut m, _) = granted_but_unused();
            m.memory_available = 60 * G;
            add_with(&mut s, project, "x", 1, change);
            Scheduler::default().decide(&s, &config(), &m, 10.0).start.len()
        };
        assert_eq!(of(&|_| {}, "/precious/x"), 1);
        assert_eq!(of(&|_| {}, "/precious/unknown"), 1);
        assert_eq!(of(&|x| x.limits.memory = Some(31 * G), "/precious/x"), 1, "all that it asked for is unused");
        assert_eq!(of(&|x| x.limits.memory = Some(32 * G), "/precious/x"), 0);
        assert_eq!(of(&|x| x.limits.timeout = Some(4000.0), "/precious/unknown"), 0, "too much work to lose");
        assert_eq!(of(&|x| x.limits.exclusive = true, "/precious/x"), 0);
        assert_eq!(of(&|x| x.items = vec![], "/precious/x"), 0, "a single command is not repeated");
        // What asked for memory keeps it all.
        let (mut s, mut m, hog) = granted_but_unused();
        m.memory_available = 60 * G;
        s.runs.get_mut(&hog).unwrap().limits.memory = Some(70 * G);
        add(&mut s, "/precious/x", "x", 1);
        assert_eq!(Scheduler::default().decide(&s, &config(), &m, 10.0).start, []);
    }

    #[test]
    fn an_unknown_job_is_watched_before_its_memory_is_lent() {
        let mut s = State::default();
        let hog = add(&mut s, "/precious/new", "new", 1);
        start(&mut s, hog, 0, 70 * G);
        add_with(&mut s, "/precious/y", "y", 1, |x| x.limits.memory = Some(30 * G));
        let at = |used: u64, time: f64| {
            let m = Measured { used: HashMap::from([((hog, 0), used)]), memory_available: 55 * G, ..plenty() };
            Scheduler::default().decide(&s, &config(), &m, time).start.len()
        };
        assert_eq!((at(10 * G, 2030.0), at(10 * G, 2061.0), at(15 * G, 2061.0), at(0, 2061.0)), (0, 1, 0, 0));
    }

    #[test]
    fn the_youngest_go_first_and_wait_for_a_place_of_their_own() {
        let (mut s, mut m, hog) = granted_but_unused();
        let id = add(&mut s, "/precious/x", "x", 4);
        let mut scheduler = Scheduler::default();
        let mut order = Vec::new();
        for time in [10.0, 20.0, 30.0, 40.0] {
            let mut d = scheduler.decide(&s, &config(), &m, time);
            d.start.truncate(1);
            order.push(d.start[0].item);
            m.used.insert((id, d.start[0].item), G);
            carry_out_all(&mut s, &d, time);
        }
        assert_eq!(scheduler.retreat(&s, &config(), &m, NOBODY, 50.0), []);
        // 10 GiB must stay free.
        m.memory_available = 8 * G + G / 2;
        let gone = scheduler.retreat(&s, &config(), &m, NOBODY, 50.0);
        assert_eq!(gone, [(id, order[3]), (id, order[2])]);
        let ending = |run: u64, item: u32| gone.contains(&(run, item));
        assert_eq!(scheduler.retreat(&s, &config(), &m, &ending, 50.25), [], "it waits for those that are ending");
        gone.iter().for_each(|&(run, item)| {
            end(&mut s, run, item, Cause::NeedsRoom);
            m.used.remove(&(run, item));
        });
        m.memory_available = 90 * G;
        assert_eq!(scheduler.decide(&s, &config(), &m, 60.0).start, [], "a pause");
        assert_eq!(scheduler.decide(&s, &config(), &m, 200.0).start, [], "not tentatively again");
        end(&mut s, hog, 0, Cause::Ok);
        let d = scheduler.decide(&s, &config(), &m, 210.0);
        assert!(d.start.len() == 2 && d.start.iter().all(|x| !x.tentative));
    }

    #[test]
    fn tentative_jobs_go_when_programs_outside_need_memory_and_before_all_others() {
        let (mut s, mut m, _) = granted_but_unused();
        let id = add(&mut s, "/precious/x", "x", 1);
        let mut scheduler = Scheduler::default();
        let d = scheduler.decide(&s, &config(), &m, 10.0);
        carry_out_all(&mut s, &d, 10.0);
        m.used.insert((id, 0), G);
        m.memory_available = 11 * G;
        assert_eq!(scheduler.retreat(&s, &config(), &m, NOBODY, 20.0), []);
        m.memory_available = 9 * G;
        assert_eq!(scheduler.retreat(&s, &config(), &m, NOBODY, 20.0), [(id, 0)]);
        assert_eq!(scheduler.victims(&s, &config())[0], (id, 0));
    }

    #[test]
    fn a_tentative_job_takes_nothing_from_the_others() {
        let (mut s, mut m, hog) = granted_but_unused();
        let id = add(&mut s, "/precious/x", "x", 3);
        let mut scheduler = Scheduler::default();
        let d = scheduler.decide(&s, &config(), &m, 10.0);
        carry_out_all(&mut s, &d, 10.0);
        m.used.extend((0..3).map(|i| ((id, i), G)));
        end(&mut s, hog, 0, Cause::Ok);
        m.used.remove(&(hog, 0));
        let big = add_with(&mut s, "/precious/big", "big", 1, |x| x.limits.memory = Some(70 * G));
        m.memory_available = 80 * G - 3 * G;
        let d = scheduler.decide(&s, &config(), &m, 20.0);
        assert_eq!(d.start, [Start { run: big, item: 0, cap: 70 * G, tentative: false }]);
        carry_out_all(&mut s, &d, 20.0);
        assert_eq!(scheduler.retreat(&s, &config(), &m, NOBODY, 21.0).len(), 3, "its whole amount is kept for it");
    }

    fn raised(s: &mut State, r: &Raise) {
        let attempt = s.runs[&r.run].attempt(r.item).unwrap().number;
        s.apply(&Event::Raised { run: r.run, item: r.item, attempt, time: 30.0, cap: r.cap, lent: r.lent }).unwrap();
    }

    #[test]
    fn the_brake_is_a_little_below_the_cap() {
        assert_eq!((brake(10 * G), brake(80 * G), brake(0)), (9 * G, 78 * G, 0));
        assert!(pressed(9 * G, 10 * G) && !pressed(8 * G, 10 * G));
        assert!(pressed(78 * G, 80 * G) && !pressed(75 * G, 80 * G));
    }

    #[test]
    fn a_cap_is_raised_from_the_pool_if_it_has_room() {
        let mut s = State::default();
        let id = add(&mut s, "/precious/x", "x", 2);
        start(&mut s, id, 0, G);
        start(&mut s, id, 1, 4 * G);
        let scheduler = Scheduler::default();
        let mut m = plenty();
        m.used = HashMap::from([((id, 0), G), ((id, 1), 4 * G)]);
        let r = scheduler.raise(&s, &config(), &m, &[(id, 1), (id, 0), (9, 9)], 20.0);
        assert_eq!(r, [Raise { run: id, item: 0, cap: 2 * G, lent: 0 }, Raise { run: id, item: 1, cap: 8 * G, lent: 0 }]);
        r.iter().for_each(|r| raised(&mut s, r));
        assert_eq!(s.runs[&id].attempt(1).unwrap().granted(), 8 * G);
        let off = Config { raise_caps: false, ..config() };
        assert_eq!(scheduler.raise(&s, &off, &m, &[(id, 0)], 20.0), []);
    }

    #[test]
    fn a_cap_grows_by_a_quarter_if_not_more_and_never_beyond_what_the_project_may_use() {
        let mut s = State::default();
        let id = add(&mut s, "/precious/x", "x", 1);
        start(&mut s, id, 0, 40 * G);
        let mut m = Measured { memory_available: 25 * G, ..plenty() };
        m.used.insert((id, 0), 40 * G);
        let scheduler = Scheduler::default();
        let r = scheduler.raise(&s, &config(), &m, &[(id, 0)], 20.0);
        assert_eq!(r, [Raise { run: id, item: 0, cap: 50 * G, lent: 0 }]);
        m.memory_available = 12 * G;
        assert_eq!(scheduler.raise(&s, &config(), &m, &[(id, 0)], 20.0), [], "neither the reserve nor the margin is touched");
        let other = add(&mut s, "/other/x", "x", 1);
        start(&mut s, other, 0, 35 * G);
        assert_eq!(scheduler.raise(&s, &config(), &plenty(), &[(other, 0)], 20.0), []);
    }

    #[test]
    fn a_cap_is_lent_when_the_pool_is_full_and_goes_when_memory_is_short() {
        let mut s = State::default();
        let id = add(&mut s, "/precious/x", "x", 2);
        start(&mut s, id, 0, 60 * G);
        start(&mut s, id, 1, 10 * G);
        let mut m = Measured { memory_available: 60 * G, ..plenty() };
        m.used = HashMap::from([((id, 0), 10 * G), ((id, 1), 10 * G)]);
        let mut scheduler = Scheduler::default();
        // The first job is not known, and may double its use.
        let r = scheduler.raise(&s, &config(), &m, &[(id, 1)], 3000.0);
        assert_eq!(r, [Raise { run: id, item: 1, cap: 20 * G, lent: 10 * G }]);
        let without = Config { tentative: false, ..config() };
        assert_eq!(scheduler.raise(&s, &without, &m, &[(id, 1)], 3000.0), [], "nobody would watch it");
        raised(&mut s, &r[0]);
        assert_eq!(s.runs[&id].attempt(1).unwrap().granted(), 10 * G, "it keeps its place in the pool");
        assert_eq!(scheduler.victims(&s, &config())[0], (id, 1));
        // Its next raise is lent too.
        m.used.insert((id, 1), 20 * G);
        assert_eq!(scheduler.raise(&s, &config(), &m, &[(id, 1)], 3000.0), [Raise { run: id, item: 1, cap: 40 * G, lent: 30 * G }]);
        m.memory_available = 9 * G;
        assert_eq!(scheduler.raise(&s, &config(), &m, &[(id, 1)], 3000.0), []);
        assert_eq!(scheduler.retreat(&s, &config(), &m, NOBODY, 3000.0), [(id, 1)]);
    }

    #[test]
    fn a_job_does_not_go_for_the_unused_part_of_its_raised_cap() {
        let mut s = State::default();
        let id = add_with(&mut s, "/precious/x", "x", 1, |x| x.limits.memory = Some(45 * G));
        start(&mut s, id, 0, 45 * G);
        raised(&mut s, &Raise { run: id, item: 0, cap: 70 * G, lent: 25 * G });
        let mut m = Measured { memory_available: 25 * G, ..plenty() };
        m.used.insert((id, 0), 46 * G);
        let mut scheduler = Scheduler::default();
        assert_eq!(scheduler.retreat(&s, &config(), &m, NOBODY, 100.0), []);
        // It only needs what it asked for, which may be file cache.
        m.used.insert((id, 0), 25 * G);
        assert_eq!(scheduler.retreat(&s, &config(), &m, NOBODY, 100.0), [(id, 0)]);
    }

    #[test]
    fn memory_for_larger_caps_is_given_only_once_and_the_oldest_job_gets_it() {
        let mut s = State::default();
        let id = add(&mut s, "/precious/x", "x", 3);
        for (item, time) in [(0, 30.0), (1, 10.0), (2, 20.0)] {
            s.apply(&Event::Started { run: id, item, attempt: 1, time, cap: 20 * G, boot: "b".into(), tentative: false }).unwrap();
        }
        let mut m = Measured { memory_available: 40 * G, ..plenty() };
        m.used = (0..3).map(|i| ((id, i), 20 * G)).collect();
        let r = Scheduler::default().raise(&s, &config(), &m, &[(id, 0), (id, 1), (id, 2)], 40.0);
        let more: u64 = r.iter().map(|r| r.cap - 20 * G).sum();
        assert!(!r.is_empty() && r[0].item == 1 && more <= 30 * G, "{r:?}");
    }

    fn promote(s: &mut State, run: u64, on: bool, time: f64) {
        s.apply(&Event::Promoted { run, on, by: "human".into(), time }).unwrap();
    }

    #[test]
    fn a_promoted_run_is_next_at_once() {
        let (mut s, mut scheduler, long, big) = a_large_job_waits();
        let new = add_with(&mut s, "/precious/new", "new", 9, |x| x.limits.memory = Some(5 * G));
        let mut without = s.clone();
        assert_eq!(count(&scheduler.decide(&without, &without_tentative(), &plenty(), 1410.0), new), 2, "10 GiB are free");
        // No patience is needed. Its cap still has to fit, so nothing that runs is at risk.
        promote(&mut s, big, true, 1410.0);
        let d = scheduler.decide(&s, &without_tentative(), &plenty(), 1411.0);
        assert_eq!(d.waiting[&big], Reason::Memory);
        assert_eq!(count(&d, new), 2, "beside it is room for two");
        for i in 0..6 {
            end(&mut s, long, i, Cause::Ok);
            let d = scheduler.decide(&s, &without_tentative(), &plenty(), 1420.0);
            assert_eq!(count(&d, big), usize::from(i >= 4), "{i}");
            if i >= 4 {
                break;
            }
        }
        promote(&mut without, big, true, 1.0);
        promote(&mut without, big, false, 2.0);
        assert_eq!(count(&scheduler.decide(&without, &without_tentative(), &plenty(), 1430.0), new), 2, "back to its usual place");
    }

    #[test]
    fn the_latest_promotion_goes_first_and_against_every_share() {
        let mut s = State::default();
        let of = |s: &mut State, project: &str, name: &str| add_with(s, project, name, 100, |x| x.limits.memory = Some(20 * G));
        let (precious, a, b) = (of(&mut s, "/precious", "p"), of(&mut s, "/other", "a"), of(&mut s, "/other", "b"));
        let decide = |s: &State| {
            let d = Scheduler::default().decide(s, &without_tentative(), &plenty(), 10.0);
            [precious, a, b].map(|r| count(&d, r))
        };
        promote(&mut s, a, true, 1.0);
        assert_eq!(decide(&s), [0, 3, 0]);
        promote(&mut s, b, true, 2.0);
        assert_eq!(decide(&s), [0, 0, 3]);
        s.apply(&Event::Held { run: b, kill: false, by: "human".into(), reason: String::new(), time: 3.0 }).unwrap();
        assert_eq!((decide(&s), s.runs[&b].promoted), ([0, 3, 0], None));
    }

    #[test]
    fn a_promoted_run_waits_for_memory_used_outside_without_blocking_an_empty_queue() {
        let mut s = State::default();
        let small = add_with(&mut s, "/precious/s", "small", 9, |x| x.limits.memory = Some(2 * G));
        start(&mut s, small, 0, 2 * G);
        let big = add_with(&mut s, "/precious/b", "big", 1, |x| x.limits.memory = Some(30 * G));
        promote(&mut s, big, true, 1.0);
        let tight = Measured { memory_available: 30 * G, disk_free: 1 << 40, used: HashMap::new() };
        let mut scheduler = Scheduler::default();
        let d = scheduler.decide(&s, &without_tentative(), &tight, 10.0);
        assert_eq!((d.waiting[&big], count(&d, small)), (Reason::MemoryOutside, 0), "what becomes free is for the large job");
        end(&mut s, small, 0, Cause::Ok);
        assert!(count(&scheduler.decide(&s, &without_tentative(), &tight, 20.0), small) > 0, "to wait for our jobs would not help");
    }

    #[test]
    fn a_promotion_lasts_until_the_run_ends() {
        let mut s = State::default();
        let id = add(&mut s, "/p", "x", 1);
        promote(&mut s, id, true, 1.0);
        start(&mut s, id, 0, G);
        end(&mut s, id, 0, Cause::MemoryCap);
        assert!(s.runs[&id].promoted.is_some(), "it needs another attempt");
        start(&mut s, id, 0, 2 * G);
        end(&mut s, id, 0, Cause::Ok);
        assert!(s.runs[&id].promoted.is_none());
    }

    #[test]
    fn small_jobs_cannot_put_off_a_large_one_for_ever() {
        let (mut s, mut scheduler, long, big) = a_large_job_waits();
        scheduler.decide(&s, &without_tentative(), &plenty(), 2100.0);
        let promised = scheduler.promised[&big];
        assert!((2900.0..4500.0).contains(&promised), "{promised}");
        let short = add_with(&mut s, "/precious/short", "short", 5000, |x| x.limits.memory = Some(5 * G));
        // Two long jobs never end. The others leave gaps, which short jobs use only until the promised time.
        (2..6).for_each(|i| end(&mut s, long, i, Cause::Ok));
        let mut now = 2100.0;
        while now < promised + 5000.0 {
            let d = scheduler.decide(&s, &without_tentative(), &plenty(), now);
            assert_eq!(count(&d, big), 0);
            assert_eq!(scheduler.promised[&big], promised);
            if now < promised - 100.0 {
                assert!(count(&d, short) > 0, "{now}");
            } else if now > promised {
                assert_eq!(count(&d, short), 0, "{now}");
            }
            carry_out(&mut s, &d);
            for item in s.runs[&short].running().collect::<Vec<_>>() {
                end(&mut s, short, item, Cause::Ok);
            }
            now += 50.0;
        }
        end(&mut s, long, 0, Cause::Ok);
        assert_eq!(count(&scheduler.decide(&s, &without_tentative(), &plenty(), now), big), 1);
        assert!(scheduler.promised.is_empty());
    }

    #[test]
    fn a_large_job_does_not_stop_others_when_the_memory_is_used_outside() {
        let mut s = State::default();
        let big = add_with(&mut s, "/precious", "big", 1, |x| x.limits.memory = Some(60 * G));
        let small = add(&mut s, "/precious", "small", 2000);
        let mut scheduler = Scheduler::default();
        let measured = Measured { memory_available: 45 * G, ..plenty() };
        for step in 0..5 {
            let d = scheduler.decide(&s, &config(), &measured, 700.0 * f64::from(step));
            assert!(count(&d, small) > 0, "step {step}");
            assert_eq!(d.waiting[&big], Reason::MemoryOutside);
            carry_out(&mut s, &d);
            for item in s.runs[&small].running().collect::<Vec<_>>() {
                end(&mut s, small, item, Cause::Ok);
            }
        }
    }

    #[test]
    fn an_exclusive_run_is_alone() {
        let mut s = State::default();
        let other = add(&mut s, "/precious", "other", 100);
        let mut scheduler = Scheduler::default();
        let d = scheduler.decide(&s, &config(), &plenty(), 0.0);
        carry_out(&mut s, &d);
        let alone = add_with(&mut s, "/precious", "alone", 2, |x| x.limits.exclusive = true);
        end(&mut s, other, d.start[0].item, Cause::Ok);
        let d = scheduler.decide(&s, &config(), &plenty(), 1.0);
        assert!(d.start.is_empty(), "the computer empties first");
        assert_eq!(d.waiting[&alone], Reason::Exclusive);
        for item in s.runs[&other].running().collect::<Vec<_>>() {
            end(&mut s, other, item, Cause::Ok);
        }
        let d = scheduler.decide(&s, &config(), &plenty(), 2.0);
        assert_eq!((d.start.len(), count(&d, alone)), (1, 1));
        carry_out(&mut s, &d);
        let d = scheduler.decide(&s, &config(), &plenty(), 3.0);
        assert!(d.start.is_empty());
        assert_eq!(d.waiting[&other], Reason::Exclusive);
    }

    #[test]
    fn caps_are_learned() {
        let mut s = State::default();
        let id = add(&mut s, "/precious", "x", 100);
        assert_eq!(cap(&s, &config(), &s.runs[&id], 0), G, "the first cap");
        start(&mut s, id, 0, G);
        let mut e = ended(&s, id, 0, Cause::Ok);
        e.peak = 4 * G;
        s.apply(&Event::Ended(Box::new(e))).unwrap();
        assert_eq!(cap(&s, &config(), &s.runs[&id], 1), 6 * G);
    }

    #[test]
    fn a_cap_is_never_above_what_the_project_may_use() {
        let mut s = State::default();
        let id = add_with(&mut s, "/other", "x", 1, |x| x.limits.memory = Some(500 * G));
        assert_eq!(cap(&s, &config(), &s.runs[&id], 0), config().other_job_memory);
    }

    #[test]
    fn an_explicit_size_grows_after_a_memory_kill() {
        let mut s = State::default();
        let id = add_with(&mut s, "/precious", "x", 1, |x| x.limits.memory = Some(2 * G));
        start(&mut s, id, 0, 2 * G);
        end(&mut s, id, 0, Cause::MemoryCap);
        assert_eq!(cap(&s, &config(), &s.runs[&id], 0), 4 * G);
    }

    #[test]
    fn a_shortage_ends_one_job_and_pauses() {
        let mut s = State::default();
        let p = add(&mut s, "/precious", "x", 100);
        let o = add(&mut s, "/other", "y", 100);
        let single = add_with(&mut s, "/other", "z", 0, |x| x.items = vec![]);
        for i in 0..5 {
            start(&mut s, o, i, G);
        }
        start(&mut s, single, 0, G);
        start(&mut s, p, 0, G);
        let mut scheduler = Scheduler::default();
        assert_eq!(scheduler.relieve(&s, &config(), &plenty(), 0.0), None);
        let short = Measured { memory_available: G, ..plenty() };
        assert_eq!(scheduler.relieve(&s, &config(), &short, 100.0).unwrap().0, o, "the project over its share");
        assert!(!scheduler.victims(&s, &config()).iter().any(|v| v.0 == single), "never what cannot be repeated");
        assert_eq!(scheduler.decide(&s, &config(), &plenty(), 130.0).waiting[&p], Reason::Recovery);
        assert!(!scheduler.decide(&s, &config(), &plenty(), 161.0).start.is_empty());
    }

    #[test]
    fn old_generations_and_young_attempts_end_first() {
        let mut s = State::default();
        let old = add(&mut s, "/precious", "x", 5);
        let new = add(&mut s, "/precious", "x", 5);
        for (run, item, time) in [(new, 0, 50.0), (old, 0, 10.0), (old, 1, 30.0)] {
            s.apply(&Event::Started { run, item, attempt: 1, time, cap: G, boot: "b".into(), tentative: false }).unwrap();
        }
        assert_eq!(Scheduler::default().victims(&s, &config()), [(old, 1), (old, 0), (new, 0)]);
    }

    #[test]
    fn many_items_do_not_slow_a_decision_much() {
        let mut s = State::default();
        add(&mut s, "/precious", "x", 100_000);
        let mut scheduler = Scheduler::default();
        let start = std::time::Instant::now();
        (0..20).for_each(|i| drop(scheduler.decide(&s, &config(), &plenty(), f64::from(i))));
        assert!(start.elapsed().as_secs_f64() < 2.0, "{:?}", start.elapsed());
    }

    /// Random days: the pool is never exceeded, nothing starts twice, and all work gets done.
    #[test]
    fn random_days_respect_every_limit_and_finish() {
        for seed in 0..60 {
            let mut random = Random::new(seed);
            let (mut s, c, mut scheduler) = (State::default(), config(), Scheduler::default());
            let mut now = 0.0;
            for _ in 0..12 {
                let project = ["/precious", "/a", "/b"][random.below(3) as usize];
                let name = format!("n{}", random.below(3));
                let items = 1 + random.below(20) as usize;
                add_with(&mut s, project, &name, items, |x| {
                    x.limits.memory = Some((1 + random.below(35)) * G);
                    x.limits.cpus = 1 + random.below(8) as u32;
                    x.limits.gpus = u32::from(random.below(6) == 0);
                    x.limits.exclusive = random.below(10) == 0;
                });
            }
            let mut steps = 0;
            while s.active().next().is_some() {
                let d = scheduler.decide(&s, &c, &plenty(), now);
                carry_out_all(&mut s, &d, now);
                // Guaranteed jobs may start where tentative ones are, which then go.
                for (run, item) in scheduler.retreat(&s, &c, &plenty(), NOBODY, now) {
                    end(&mut s, run, item, Cause::NeedsRoom);
                }
                let running: Vec<(&Run, u32)> = s.active().flat_map(|r| r.running().map(move |i| (r, i))).collect();
                let caps = |all: bool| -> u64 { running.iter().map(|(r, i)| r.attempt(*i).unwrap()).filter(|a| all || !a.tentative).map(|a| a.cap).sum() };
                assert!(caps(false) <= c.pool_memory && caps(true) <= c.most_together(100 * G));
                assert!(running.iter().map(|(r, _)| r.limits.cpus).sum::<u32>() <= c.pool_cpus);
                assert!(running.iter().map(|(r, _)| r.limits.gpus).sum::<u32>() <= c.gpus);
                assert!(running.len() == 1 || running.iter().all(|(r, _)| !r.limits.exclusive));
                assert!(!running.is_empty(), "seed {seed}: work waits but nothing runs: {:?}", d.waiting);
                let (run, item) = (running[random.below(running.len() as u64) as usize].0.id, 0);
                let item = s.runs[&run].running().nth(item).unwrap();
                end(&mut s, run, item, Cause::Ok);
                now += random.below(300) as f64;
                steps += 1;
                assert!(steps < 5000);
            }
        }
    }
}
