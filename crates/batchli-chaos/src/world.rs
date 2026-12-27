//! One computer, its agents and their jobs, in steps of one second. With Batchli, the real rules of `batchli-core`
//! decide what starts, with which cap, and what ends.

use crate::workload::{stream, Activity, Agent, Computer, Experiment, Task, GIB};
use batchli_core::arguments::Limits;
use batchli_core::event::{Ended, Event, Submission};
use batchli_core::items::Template;
use batchli_core::outcome::Cause;
use batchli_core::random::Random;
use batchli_core::schedule::{Config, Measured, Scheduler};
use batchli_core::state::State;
use std::collections::BTreeMap;

const DAY: f64 = 86400.0;
const STEP: f64 = 1.0;
/// The scheduler is asked at every change, and otherwise this often.
const ROUND: f64 = 10.0;
/// An agent without a queue that finds too little memory looks again after this time.
const LOOK_AGAIN: f64 = 60.0;
/// After a loss an agent waits for up to twice this time before it starts the experiment again, then four times, and so on.
const BACK_OFF: f64 = 600.0;
/// Speed of everything while the computer swaps.
const SWAPPING: f64 = 0.2;
/// Bytes per second of a task that allocates without limit.
const LEAK: f64 = 0.2 * GIB;
/// The part of the free memory that an agent takes when it looks: it knows that others work here too.
const MODEST: f64 = 0.5;
const DESKTOP: f64 = 6.0 * GIB;
/// Unfinished experiments that an agent has at the most.
const MOST_AT_ONCE: usize = 3;
/// Experiments of the last two days are left out of the turnaround: they had too little time.
const TAIL: f64 = 2.0 * DAY;

#[derive(Clone, Copy, Debug)]
pub struct Scenario {
    pub batchli: bool,
    /// The part of the experiments that start without Batchli although it is there.
    pub bypass: f64,
    /// The part of the experiments, started without Batchli, for which nobody looks at the free memory.
    pub careless: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub computer: Computer,
    pub days: f64,
    /// Multiplies how often agents submit experiments.
    pub load: f64,
    /// A fixed number of agents, instead of 5 to 20 chosen by the seed.
    pub agents: Option<u64>,
    /// How likely the whole session goes down when memory and swap are full. Otherwise the largest process ends, and
    /// with it the agent that started it.
    pub session_crash: f64,
    /// Somebody can restart the computer at night too.
    pub night_watch: bool,
    /// Another value for the setting `patience` of Batchli, in seconds.
    pub patience: Option<f64>,
    pub tentative: bool,
    pub raise_caps: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Outcome {
    pub agents: u64,
    /// Memory and swap were full, and how often this took the session down.
    pub exhausted: u32,
    pub crashes: u32,
    /// Agents lost: all of them in a crash of the session.
    pub agents_lost: u64,
    /// Seconds during which the computer was down, and during which it swapped.
    pub down: f64,
    pub swapping: f64,
    pub finished: u32,
    pub failed_items: u32,
    /// Seconds of the whole computer.
    pub useful: f64,
    pub wasted: f64,
    /// Jobs that Batchli ended at their cap, or to free memory.
    pub capped: u32,
    pub relieved: u32,
    /// Jobs of Batchli that started in memory granted to others, and other ones that the kernel ended for a full pool.
    pub tentative: u32,
    pub innocent: u32,
    pub raised: u32,
    /// Seconds from submission to the end. For unfinished experiments, the time until the end of the simulation.
    pub turnaround: Vec<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Quick,
    /// Started by the agent itself.
    Direct { experiment: usize, item: usize },
    Queued { experiment: usize, run: u64, item: u32, attempt: u32, cap: f64, tentative: bool },
}

struct Job {
    kind: Kind,
    agent: usize,
    task: Task,
    started: f64,
    progress: f64,
    memory: f64,
}

enum Way {
    /// Like `xargs -P`: a fixed number at once, and it never looks again.
    Direct { waiting: Vec<usize>, running: usize, parallel: usize, limit: usize, look: f64, losses: u32 },
    Queued,
}

struct Active {
    agent: usize,
    spec: Experiment,
    submitted: f64,
    left: usize,
    way: Way,
}

struct Person {
    agent: Agent,
    next: Option<Experiment>,
    think_until: f64,
    quick: (Task, f64),
    down_until: f64,
    open: Vec<usize>,
    waits: bool,
}

struct Queue {
    state: State,
    config: Config,
    scheduler: Scheduler,
    changed: bool,
    asked: f64,
}

pub struct World {
    settings: Settings,
    scenario: Scenario,
    activity: Activity,
    people: Vec<Person>,
    experiments: BTreeMap<usize, Active>,
    count: usize,
    jobs: Vec<Job>,
    queue: Queue,
    luck: Random,
    down_until: Option<f64>,
    now: f64,
    pub outcome: Outcome,
}

/// Day 0 begins at 8:00. A crash between 23:00 and 7:00 waits until the morning.
fn awake_from(time: f64) -> f64 {
    let clock = (time / 3600.0 + 8.0) % 24.0;
    if clock >= 23.0 {
        time + (31.0 - clock) * 3600.0
    } else if clock < 7.0 {
        time + (7.0 - clock) * 3600.0
    } else {
        time
    }
}

impl World {
    pub fn new(settings: Settings, scenario: Scenario, seed: u64) -> Self {
        let agents = settings.agents.unwrap_or_else(|| 5 + stream(seed, 4, 0).below(16));
        let people = (0..agents)
            .map(|n| {
                let mut agent = Agent::new(seed, n);
                let first = agent.next_experiment(&settings.computer);
                let quick = agent.next_quick();
                let think_until = first.thought;
                Person { agent, next: Some(first), think_until, quick, down_until: 0.0, open: Vec::new(), waits: false }
            })
            .collect();
        let c = &settings.computer;
        let mut config = Config::for_computer(c.memory as u64, c.threads, 0);
        config.patience = settings.patience.unwrap_or(config.patience);
        config.tentative = settings.tentative;
        config.raise_caps = settings.raise_caps;
        World {
            activity: Activity::new(seed, settings.days * DAY),
            people,
            experiments: BTreeMap::new(),
            count: 0,
            jobs: Vec::new(),
            queue: Queue {
                state: State::default(),
                config,
                scheduler: Scheduler::default(),
                changed: false,
                asked: 0.0,
            },
            luck: stream(seed, 5, 0),
            down_until: None,
            now: 0.0,
            outcome: Outcome { agents, ..Outcome::default() },
            settings,
            scenario,
        }
    }

    pub fn run(mut self) -> Outcome {
        let end = self.settings.days * DAY;
        while self.now < end {
            self.now += STEP;
            if let Some(until) = self.down_until {
                self.outcome.down += STEP;
                if self.now < until {
                    continue;
                }
                self.down_until = None;
            }
            self.work();
            self.full_pool();
            self.exhaustion();
            if self.down_until.is_none() {
                self.agents();
                self.launch();
                self.serve();
            }
        }
        for a in self.experiments.values().filter(|a| a.submitted < end - TAIL) {
            self.outcome.turnaround.push(end - a.submitted);
        }
        self.outcome
    }

    fn used(&self) -> f64 {
        let agents = self.people.iter().filter(|p| p.down_until <= self.now).map(|p| p.agent.memory);
        DESKTOP + agents.sum::<f64>() + self.jobs.iter().map(|j| j.memory).sum::<f64>()
    }

    fn available(&self) -> f64 {
        (self.settings.computer.memory - self.used()).max(0.0)
    }

    /// All jobs advance by one step; those that finish or exceed their cap end.
    fn work(&mut self) {
        let wanted: u32 = self.jobs.iter().map(|j| j.task.threads).sum();
        let mut speed = (f64::from(self.settings.computer.threads) / f64::from(wanted.max(1))).min(1.0);
        if self.used() > self.settings.computer.memory {
            speed *= SWAPPING;
            self.outcome.swapping += STEP;
        }
        let mut ended = Vec::new();
        for (i, j) in self.jobs.iter_mut().enumerate() {
            j.progress += speed * STEP;
            if j.task.leaks {
                j.memory += speed * LEAK * STEP;
            } else {
                j.memory = j.task.peak * (j.progress / (j.task.duration * j.task.ramp)).min(1.0);
            }
            if matches!(j.kind, Kind::Queued { cap, .. } if j.memory > cap) {
                ended.push((i, Cause::MemoryCap));
            } else if !j.task.leaks && j.progress >= j.task.duration {
                ended.push((i, Cause::Ok));
            }
        }
        for (i, cause) in ended.into_iter().rev() {
            if cause == Cause::MemoryCap && self.raise(i) {
                continue;
            }
            self.end(i, cause);
        }
    }

    /// A job at its cap gets a larger one if there is memory. The real brake holds it for longer than one step.
    fn raise(&mut self, index: usize) -> bool {
        let measured = self.measured();
        let memory = self.jobs[index].memory;
        let Kind::Queued { run, item, attempt, cap, .. } = &mut self.jobs[index].kind else { return false };
        let q = &mut self.queue;
        while memory > *cap {
            let Some(r) = q.scheduler.raise(&q.state, &q.config, &measured, &[(*run, *item)], self.now).pop() else { return false };
            let event = Event::Raised { run: *run, item: *item, attempt: *attempt, time: self.now, cap: r.cap, lent: r.lent };
            q.state.apply(&event).expect("a larger cap for a running job");
            self.outcome.raised += 1;
            *cap = r.cap as f64;
        }
        true
    }

    /// Remove a job, and tell whoever started it.
    fn end(&mut self, index: usize, cause: Cause) {
        let job = self.jobs.swap_remove(index);
        let size = job.task.size(&self.settings.computer);
        let done = cause == Cause::Ok;
        if job.kind != Kind::Quick {
            if done {
                self.outcome.useful += size;
            } else {
                self.outcome.wasted += size * (job.progress / job.task.duration).min(1.0);
            }
        }
        match job.kind {
            Kind::Quick => {}
            Kind::Direct { experiment, item } => {
                let Some(a) = self.experiments.get_mut(&experiment) else { return };
                let Way::Direct { waiting, running, .. } = &mut a.way else { return };
                *running -= 1;
                if done || job.task.leaks {
                    // The agent finds out which item was broken, and leaves it out.
                    a.left -= 1;
                    self.outcome.failed_items += u32::from(!done);
                } else {
                    waiting.push(item);
                }
                self.close(experiment);
            }
            Kind::Queued { experiment, run, item, attempt, cap, tentative } => {
                // As in the service: a tentative job at its cap is tried again with a place of its own.
                let cause = if tentative && cause == Cause::MemoryCap { Cause::NeedsRoom } else { cause };
                self.outcome.capped += u32::from(cause == Cause::MemoryCap);
                self.outcome.relieved += u32::from(cause == Cause::NeedsRoom);
                let most = self.queue.config.most(&self.queue.state.runs[&run].project);
                let elapsed = self.now - job.started;
                let event = Event::Ended(Box::new(Ended {
                    run,
                    item,
                    attempt,
                    time: self.now,
                    cause,
                    code: done.then_some(0),
                    signal: (!done).then_some(9),
                    peak: job.memory.min(cap) as u64,
                    elapsed,
                    cpu: job.progress,
                    progress: false,
                    most,
                    values: BTreeMap::new(),
                }));
                self.queue.state.apply(&event).expect("the end of a running job");
                self.queue.changed = true;
                let r = &self.queue.state.runs[&run];
                if let Some(a) = self.experiments.get_mut(&experiment) {
                    a.left = r.entries.len() - (r.done + r.failed) as usize;
                }
                if r.ended() {
                    self.outcome.failed_items += r.failed;
                    // The simulation needs no results, and months of them would fill real memory.
                    self.queue.state.runs.get_mut(&run).expect("exists").entries = Vec::new();
                    self.close(experiment);
                }
            }
        }
    }

    /// The agent sees that an experiment has nothing left to do.
    fn close(&mut self, experiment: usize) {
        if self.experiments.get(&experiment).is_none_or(|a| a.left > 0) {
            return;
        }
        let Some(a) = self.experiments.remove(&experiment) else { return };
        self.outcome.finished += 1;
        if a.submitted < self.settings.days * DAY - TAIL {
            self.outcome.turnaround.push(self.now - a.submitted);
        }
        let p = &mut self.people[a.agent];
        p.open.retain(|&e| e != experiment);
        if p.waits && p.open.is_empty() {
            p.waits = false;
            let thought = p.next.as_ref().map_or(0.0, |e| e.thought);
            p.think_until = self.now + thought / (self.settings.load * self.activity.at(self.now));
        }
    }

    /// The cap of all jobs of Batchli together. The kernel ends the job with the highest score.
    fn full_pool(&mut self) {
        let pool = self.queue.config.most_together(self.settings.computer.memory as u64) as f64;
        let queued = |j: &Job| matches!(j.kind, Kind::Queued { .. });
        while self.jobs.iter().filter(|j| queued(j)).map(|j| j.memory).sum::<f64>() > pool {
            let score = |j: &Job| j.memory / pool + if matches!(j.kind, Kind::Queued { tentative: true, .. }) { 1.0 } else { 0.5 };
            let chosen = (0..self.jobs.len()).filter(|&i| queued(&self.jobs[i])).max_by(|&a, &b| score(&self.jobs[a]).total_cmp(&score(&self.jobs[b])));
            let Some(i) = chosen else { return };
            self.outcome.innocent += u32::from(matches!(self.jobs[i].kind, Kind::Queued { tentative: false, .. }));
            self.end(i, Cause::MemoryCap);
        }
    }

    /// Memory and swap are full.
    fn exhaustion(&mut self) {
        let c = self.settings.computer;
        while self.used() > c.memory + c.swap {
            self.outcome.exhausted += 1;
            if self.luck.uniform() < self.settings.session_crash {
                return self.crash();
            }
            let largest = (0..self.jobs.len()).max_by(|&a, &b| self.jobs[a].memory.total_cmp(&self.jobs[b].memory));
            let Some(i) = largest else { return self.crash() };
            if matches!(self.jobs[i].kind, Kind::Queued { .. }) {
                self.end(i, Cause::MemoryCap);
            } else {
                let agent = self.jobs[i].agent;
                self.outcome.agents_lost += 1;
                self.lose(agent, self.now);
            }
        }
    }

    /// An agent and everything it started directly disappear. It returns with its context restored.
    fn lose(&mut self, agent: usize, restart: f64) {
        while let Some(i) = self.jobs.iter().position(|j| j.agent == agent && !matches!(j.kind, Kind::Queued { .. })) {
            self.end(i, Cause::Lost);
        }
        let ready = restart + self.luck.log_uniform(120.0, 1200.0);
        let p = &mut self.people[agent];
        p.down_until = ready;
        p.think_until = p.think_until.max(ready);
        for e in &p.open {
            // Finished items are kept. The agent has learned to look first, how much one item needs, and to run fewer.
            if let Some(Active { spec, way: Way::Direct { parallel, limit, look, losses, .. }, .. }) = self.experiments.get_mut(e) {
                spec.care = 1.0;
                spec.guess = spec.items.iter().map(|t| t.peak).fold(spec.guess, f64::max);
                if *parallel > 0 {
                    *limit = (*parallel / 2).max(1);
                }
                *parallel = 0;
                // Twice as long each time, so that they do not all start the same jobs together again.
                *losses += 1;
                *look = ready + BACK_OFF * 2f64.powi((*losses).min(6) as i32) * self.luck.uniform();
            }
        }
    }

    /// Everything goes down, the jobs of Batchli too, until somebody restarts the computer.
    fn crash(&mut self) {
        self.outcome.crashes += 1;
        self.outcome.agents_lost += self.people.len() as u64;
        let seen = if self.settings.night_watch { self.now } else { awake_from(self.now) };
        let restart = seen + self.luck.log_uniform(300.0, 1800.0);
        while let Some(i) = self.jobs.iter().position(|j| matches!(j.kind, Kind::Queued { .. })) {
            self.end(i, Cause::Suspect);
        }
        for agent in 0..self.people.len() {
            self.lose(agent, restart);
        }
        self.down_until = Some(restart);
    }

    /// Agents submit experiments and start quick commands.
    fn agents(&mut self) {
        for n in 0..self.people.len() {
            let p = &mut self.people[n];
            if self.now < p.down_until {
                continue;
            }
            p.quick.1 -= STEP;
            if p.quick.1 <= 0.0 {
                let next = p.agent.next_quick();
                let task = std::mem::replace(&mut p.quick, next).0;
                let kind = Kind::Quick;
                self.jobs.push(Job { kind, agent: n, task, started: self.now, progress: 0.0, memory: 0.0 });
            }
            if !p.waits && self.now >= p.think_until {
                self.submit(n);
            }
        }
    }

    fn submit(&mut self, n: usize) {
        let id = self.count;
        self.count += 1;
        let c = self.settings.computer;
        let p = &mut self.people[n];
        let next = p.agent.next_experiment(&c);
        let thought = next.thought;
        let Some(spec) = p.next.replace(next) else { return };
        p.open.push(id);
        p.waits = !spec.parallel || p.open.len() >= MOST_AT_ONCE;
        p.think_until = self.now + thought / (self.settings.load * self.activity.at(self.now));
        let way = if self.scenario.batchli && spec.bypass >= self.scenario.bypass {
            let project = format!("/project-{}", n % 4);
            let submission = Submission {
                run: self.queue.state.next_id(),
                directory: project.clone(),
                project,
                name: format!("experiment-{n}-{}", spec.program),
                submitter: format!("agent:{n}"),
                template: Template::Arguments(vec![format!("./program-{n}-{}", spec.program), "{}".into()]),
                stored: None,
                hash: Some(id.to_string()),
                items: (0..spec.items.len()).map(|i| vec![i.to_string()]).collect(),
                limits: Limits { cpus: spec.threads, ..Limits::default() },
                after: Vec::new(),
                environment: Vec::new(),
                // Where to find the experiment again.
                secrets: vec![id.to_string()],
                time: self.now,
            };
            self.queue.state.apply(&Event::Submitted(Box::new(submission))).expect("a new run");
            self.queue.changed = true;
            Way::Queued
        } else {
            let waiting = (0..spec.items.len()).rev().collect();
            Way::Direct { waiting, running: 0, parallel: 0, limit: usize::MAX, look: self.now, losses: 0 }
        };
        self.experiments.insert(id, Active { agent: n, left: spec.items.len(), spec, submitted: self.now, way });
    }

    /// Experiments that agents run themselves.
    fn launch(&mut self) {
        let c = self.settings.computer;
        // All that look in the same second see the same free memory.
        let mut available = None;
        let ids: Vec<usize> = self.experiments.iter().filter(|(_, a)| matches!(a.way, Way::Direct { .. })).map(|(i, _)| *i).collect();
        for id in ids {
            let agent = self.experiments[&id].agent;
            if self.now < self.people[agent].down_until {
                continue;
            }
            let free = match &self.experiments[&id].way {
                Way::Direct { parallel: 0, look, .. } if self.now >= *look => *available.get_or_insert_with(|| self.available()),
                _ => 0.0,
            };
            let Some(Active { spec, way: Way::Direct { waiting, running, parallel, limit, look, .. }, .. }) =
                self.experiments.get_mut(&id)
            else {
                continue;
            };
            if *parallel == 0 {
                if self.now < *look {
                    continue;
                }
                let room = if spec.care < self.scenario.careless { 0.8 * c.memory } else { MODEST * (free - 0.1 * c.memory) };
                let threads = (c.threads / spec.threads) as usize;
                // One item may take more than its modest part, if it fits.
                let one = usize::from(free - 0.1 * c.memory >= spec.guess);
                *parallel = ((room / spec.guess).max(0.0) as usize).max(one).min(threads).min(*limit);
                if *parallel == 0 {
                    *look = self.now + LOOK_AGAIN;
                    continue;
                }
            }
            while *running < *parallel {
                let Some(item) = waiting.pop() else { break };
                *running += 1;
                let kind = Kind::Direct { experiment: id, item };
                let task = spec.items[item];
                self.jobs.push(Job { kind, agent, task, started: self.now, progress: 0.0, memory: 0.0 });
            }
        }
    }

    fn measured(&self) -> Measured {
        let used = self.jobs.iter().filter_map(|j| match j.kind {
            Kind::Queued { run, item, .. } => Some(((run, item), j.memory as u64)),
            _ => None,
        });
        Measured { memory_available: self.available() as u64, disk_free: u64::MAX, used: used.collect() }
    }

    /// One round of the service: protect the computer, then start what fits.
    fn serve(&mut self) {
        if self.queue.state.active().next().is_none() {
            return;
        }
        let mut measured = self.measured();
        let gone = self.queue.scheduler.retreat(&self.queue.state, &self.queue.config, &measured, &|_, _| false, self.now);
        for key in &gone {
            let found = self.jobs.iter().position(|j| matches!(j.kind, Kind::Queued { run, item, .. } if (run, item) == *key));
            if let Some(i) = found {
                self.end(i, Cause::NeedsRoom);
            }
        }
        if !gone.is_empty() {
            measured = self.measured();
        }
        let q = &mut self.queue;
        if let Some(victim) = q.scheduler.relieve(&q.state, &q.config, &measured, self.now) {
            let found = self.jobs.iter().position(|j| matches!(j.kind, Kind::Queued { run, item, .. } if (run, item) == victim));
            if let Some(i) = found {
                self.end(i, Cause::NeedsRoom);
            }
        }
        let q = &mut self.queue;
        if !q.changed && self.now - q.asked < ROUND {
            return;
        }
        (q.changed, q.asked) = (false, self.now);
        for s in q.scheduler.decide(&q.state, &q.config, &measured, self.now).start {
            let run = &q.state.runs[&s.run];
            let attempt = run.entries[s.item as usize].attempts + 1;
            let experiment: usize = run.secrets[0].parse().expect("the number of an experiment");
            let start = Event::Started { run: s.run, item: s.item, attempt, time: self.now, cap: s.cap, boot: String::new(), tentative: s.tentative };
            self.outcome.tentative += u32::from(s.tentative);
            q.state.apply(&start).expect("a start that the scheduler chose");
            q.changed = true;
            let a = &self.experiments[&experiment];
            self.jobs.push(Job {
                kind: Kind::Queued { experiment, run: s.run, item: s.item, attempt, cap: s.cap as f64, tentative: s.tentative },
                agent: a.agent,
                task: a.spec.items[s.item as usize],
                started: self.now,
                progress: 0.0,
                memory: 0.0,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(days: f64) -> Settings {
        let computer = Computer { memory: 128.0 * GIB, swap: 8.0 * GIB, threads: 32 };
        Settings { computer, days, load: 1.0, agents: Some(12), session_crash: 1.0, night_watch: false, patience: None, tentative: true, raise_caps: true }
    }
    const WITH: Scenario = Scenario { batchli: true, bypass: 0.0, careless: 0.0 };
    const CARELESS: Scenario = Scenario { batchli: false, bypass: 0.0, careless: 1.0 };

    #[test]
    fn a_crash_at_night_waits_until_seven() {
        assert_eq!(awake_from(0.0), 0.0);
        assert_eq!(awake_from(15.0 * 3600.0), 23.0 * 3600.0); // 23:00
        assert_eq!(awake_from(20.0 * 3600.0), 23.0 * 3600.0); // 4:00
        assert_eq!(awake_from(23.0 * 3600.0), 23.0 * 3600.0); // 7:00
    }

    #[test]
    fn the_same_seed_gives_the_same_outcome() {
        let run = || World::new(settings(2.0), WITH, 1).run();
        let (a, b) = (run(), run());
        assert!(a.finished > 0);
        assert_eq!(format!("{a:?}"), format!("{b:?}"));
    }

    #[test]
    fn careless_agents_exhaust_memory() {
        let o = World::new(settings(3.0), CARELESS, 1).run();
        assert!(o.crashes > 0 && o.down > 0.0 && o.wasted > 0.0);
        assert_eq!(o.agents_lost, u64::from(o.crashes) * 12);
    }

    #[test]
    fn without_session_crashes_the_computer_stays_up() {
        let s = Settings { session_crash: 0.0, ..settings(3.0) };
        let o = World::new(s, CARELESS, 1).run();
        assert!(o.exhausted > 0);
        assert_eq!((o.crashes, o.down), (0, 0.0));
    }

    #[test]
    fn jobs_and_experiments_agree() {
        for scenario in [WITH, CARELESS, Scenario { bypass: 0.5, careless: 0.3, ..WITH }] {
            let mut w = World::new(settings(1.0), scenario, 2);
            for _ in 0..86400 {
                w.now += STEP;
                if w.down_until.is_some_and(|t| w.now < t) {
                    assert!(w.jobs.is_empty());
                    continue;
                }
                w.down_until = None;
                w.work();
                w.exhaustion();
                if w.down_until.is_none() {
                    w.agents();
                    w.launch();
                    w.serve();
                    let granted = |j: &Job| if let Kind::Queued { run, item, .. } = j.kind { w.queue.state.runs[&run].attempt(item).map_or(0, |a| a.granted()) } else { 0 };
                    assert!(w.jobs.iter().map(granted).sum::<u64>() <= w.queue.config.pool_memory);
                }
                let open: usize = w.people.iter().map(|p| p.open.len()).sum();
                assert_eq!(open, w.experiments.len());
                for (id, a) in &w.experiments {
                    let Way::Direct { waiting, running, .. } = &a.way else { continue };
                    let here = |j: &&Job| matches!(j.kind, Kind::Direct { experiment, .. } if experiment == *id);
                    assert_eq!((*running, waiting.len() + running), (w.jobs.iter().filter(here).count(), a.left));
                }
            }
        }
    }
}
