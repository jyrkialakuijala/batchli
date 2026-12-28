//! The service: it measures, asks `batchli-core` what to do, records it in the journal, and does it.
//!
//! Order matters. A start is recorded before it happens, so nothing runs that the journal does not know. An end is
//! recorded after the output has its final name, so a finished item always has its files.

use crate::clean::{self, Cleaner, Task};
use crate::files::{at, attempt_folder, disk_size, item_folder, run_folder, tail, write_whole};
use crate::job::Order;
use crate::journal::Journal;
use crate::guard::Shot;
use crate::gate::Gate;
use crate::launcher::{End, Launch, Launcher, Limit, Observation};
use crate::log::{Level, Log};
use crate::programs;
use crate::secrets;
use crate::statistics::{Moment, Profile, Statistics};
use crate::wake;
use batchli_core::digest;
use batchli_core::event::{read_limits, read_template, Ended, Event, Submission, COLUMN};
use batchli_core::hash::{hash64, item_seed};
use batchli_core::items::{check_name, Item, MAX_ITEMS};
use batchli_core::message::Message;
use batchli_core::outcome::{classify, push_end, signal_name, Cause, Evidence};
use batchli_core::report::Reports;
use batchli_core::schedule::{brake, cap, pressed, Config, Measured, Reason, Scheduler, Start};
use batchli_core::state::{Run, State};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

type Key = (u64, u32);

#[derive(Clone, Copy, Debug, Default)]
struct Use {
    memory: u64,
    /// What the kernel cannot take back, for the brake.
    held: u64,
    peak: u64,
    cpu: f64,
    profile: Profile,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Waiter {
    pub run: u64,
    pub count: Option<u32>,
    pub deadline: Option<f64>,
}

#[derive(Debug)]
pub enum Answer {
    Now(Message),
    /// Answer when `waited` says so.
    Later(Waiter),
}

/// Measurements that do not depend on jobs.
#[derive(Clone, Copy, Debug)]
pub struct Room {
    pub memory_available: u64,
    pub disk_free: u64,
}

pub struct Service<L: Launcher> {
    pub state: State,
    pub config: Config,
    launcher: L,
    journal: Journal,
    scheduler: Scheduler,
    root: PathBuf,
    boot: String,
    /// Added to the jobs' PATH, so that they find `batchli report`.
    tools: Option<PathBuf>,
    /// Why this service is ending a job.
    ending: HashMap<Key, Cause>,
    /// Ended by the guard of the memory, but not in the log yet.
    shots: Vec<Shot>,
    told: HashSet<Key>,
    used: HashMap<Key, Use>,
    /// Jobs whose cap could not be raised: they run without a brake up to it.
    released: HashSet<Key>,
    /// Jobs whose new limits are not in force yet, and how often that failed.
    unset: BTreeMap<Key, u32>,
    waiting: BTreeMap<u64, Reason>,
    log: Log,
    statistics: Statistics,
    /// The gate before the AI model.
    pub ai: Arc<Gate>,
    /// CPU time of jobs that is not in the statistics yet.
    cpu: f64,
    /// Jobs that have ended, but whose end could not be written to the journal yet.
    unwritten: BTreeMap<Key, (Event, String, PathBuf)>,
    /// Requests to stop that could not be written yet. Nothing starts before they are.
    holds: Vec<Event>,
    /// How often in a row a job could not be told to end.
    deaf: HashMap<Key, u32>,
    disk_checked: f64,
    cleaner: Cleaner,
    /// When to look for old files next.
    clean_at: Option<f64>,
    /// How much is given up for disk space: 0 nothing, 1 outputs of failed attempts, 2 also logs.
    shortage: u32,
    /// Runs that were looked through, and how many of the two times to keep files had passed then. Nothing is added to a
    /// run that has ended, unless it starts again.
    cleaned: HashMap<u64, usize>,
    /// Something is in the trash.
    trash: bool,
}

/// Lines about one run or item in the answer to `logs`. Agents pay for every word they read.
const HISTORY: usize = 10;
/// Failed items whose output is read to group them.
const FAILURES: usize = 500;
/// Seconds between looks for the largest writer: it reads whole folders.
const DISK_PAUSE: f64 = 5.0;
/// Seconds between looks for old files, normally and while the disk is so full that nothing starts.
const CLEAN_PAUSE: f64 = 3600.0;
const CLEAN_PAUSE_SHORT: f64 = 60.0;
/// While the disk is that full, failed outputs and logs are kept only this long: enough to look at a fresh failure.
const KEEP_OUTPUT_SHORT: f64 = 3600.0;
const KEEP_LOGS_SHORT: f64 = 86400.0;
/// Rounds after which a job that cannot be ended is reported.
const DEAF: u32 = 20;
/// A job that is older than this many seconds when it is seen first was started by an earlier service.
const ADOPTED: f64 = 5.0;

/// The bytes that a job has written as text. A file that does not exist is empty.
fn log_size(folder: &Path) -> u64 {
    ["stdout", "stderr", "reports"].iter().filter_map(|n| fs::metadata(folder.join(n)).ok()).map(|m| m.len()).sum()
}

/// The last line that a program wrote, which mostly names its error. Reports do not count.
fn last_line(text: &str) -> String {
    let lines = text.lines().map(|l| l.trim_end().rsplit('\r').next().unwrap_or("").trim());
    short(lines.rev().find(|l| !l.is_empty() && !l.starts_with("@batchli")).unwrap_or(""))
}

fn short(text: &str) -> String {
    text.chars().take(200).collect()
}

pub fn error(code: &str, problem: impl Into<String>, hint: impl Into<String>) -> Message {
    Message::new("error").with("error", code).with("problem", problem.into()).with("hint", hint.into())
}

fn pairs(m: &Message, key: &str) -> Vec<(String, String)> {
    m.all(key).filter_map(|e| e.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn missing(names: &[String]) -> String {
    names.iter().map(|n| format!(" --env {n}")).collect()
}

fn internal(problem: String) -> Message {
    error("internal", problem, "Look at: journalctl --user -u batchlid")
}

impl<L: Launcher> Service<L> {
    pub fn open(root: &Path, config: Config, launcher: L, boot: &str, tools: Option<PathBuf>) -> Result<Self, String> {
        at(root, fs::create_dir_all(root))?;
        let (journal, events) = Journal::open(&root.join("journal"))?;
        let mut state = State::default();
        for (i, event) in events.iter().enumerate() {
            state.apply(event).map_err(|e| format!("the journal contradicts itself at event {}: {e}", i + 1))?;
        }
        let mut log = Log::open(root);
        if let Some(notice) = &journal.notice {
            log.trouble(Level::Error, notice, crate::computer::now());
        }
        let ai = Gate::new(&config);
        // An earlier service may have ended between the journal and the kernel.
        let raised = |r: &Run, i: u32| r.attempt(i).is_some_and(|a| a.cap > a.first_cap);
        let unset = state.active().flat_map(|r| r.running().filter(|i| raised(r, *i)).map(|i| ((r.id, i), 0))).collect();
        Ok(Service {
            state,
            config,
            ai,
            launcher,
            journal,
            scheduler: Scheduler::default(),
            root: root.to_path_buf(),
            boot: boot.to_string(),
            tools,
            shots: Vec::new(),
            ending: HashMap::new(),
            told: HashSet::new(),
            used: HashMap::new(),
            released: HashSet::new(),
            unset,
            waiting: BTreeMap::new(),
            log,
            statistics: Statistics::open(root),
            cpu: 0.0,
            unwritten: BTreeMap::new(),
            holds: Vec::new(),
            deaf: HashMap::new(),
            disk_checked: f64::NEG_INFINITY,
            cleaner: Cleaner::default(),
            clean_at: None,
            shortage: 0,
            cleaned: HashMap::new(),
            // Perhaps an earlier service could not finish.
            trash: clean::trash(root).exists(),
        })
    }

    /// Note in the log that the service has started, and return what was noted.
    pub fn started(&mut self, version: &str, now: f64) -> Message {
        let running: usize = self.state.active().map(|r| r.running().len()).sum();
        let m = Message::new("service_started")
            .with("version", version)
            .with("pool_memory", self.config.pool_memory)
            .with("pool_cpus", self.config.pool_cpus)
            .with("active_runs", self.state.active().count())
            .with("running_jobs", running)
            .with("storage", self.root.display());
        self.log.add(Level::Info, &m, now);
        self.statistics.settings(version, &self.config, now);
        m
    }

    /// Write a line about a run into its own log and, unless it is routine, into that of the service.
    fn note(&mut self, run: u64, level: Level, line: &Message, now: f64) {
        if let Some(r) = self.state.runs.get(&run) {
            self.log.add_to_run(&run_folder(&self.root, r), level, line, now);
        }
        if !["start", "end"].contains(&line.verb.as_str()) {
            self.log.add(level, line, now);
        }
    }

    /// The beginning of a line in the log about one job.
    fn about(&self, action: &str, (run, item): Key) -> Message {
        let mut m = Message::new(action).with("run", run);
        if let Some(r) = self.state.runs.get(&run) {
            m.push("name", &r.name);
            m.push("item", short(&r.entries[item as usize].item.text()));
            m.push("attempt", r.entries[item as usize].attempts);
        }
        m
    }

    /// Write to the journal, then change the state. Nothing that the state refuses reaches the journal.
    fn record(&mut self, events: &[Event]) -> Result<(), String> {
        events.iter().try_for_each(|e| self.state.check(e))?;
        self.journal.append(events)?;
        events.iter().try_for_each(|e| self.state.apply(e))
    }

    /// Unit names contain a hash of the storage folder, so that two services never touch each other's jobs.
    fn unit(&self, run: u64, item: u32, attempt: u32) -> String {
        let hash = hash64(self.root.as_os_str().as_encoded_bytes()) as u32;
        format!("batchli-{hash:08x}-r{run}-i{item}-a{attempt}.service")
    }

    pub fn busy(&self) -> bool {
        self.state.active().any(|r| r.running().len() > 0)
    }

    /// One round: collect what ended, end what must end, start what fits.
    ///
    /// The computer is protected first: nothing that can fail, such as a journal on a full disk, may keep the service
    /// from ending jobs. Only starts depend on it.
    pub fn tick(&mut self, room: Room, now: f64) -> Result<(), String> {
        let written = self.write_holds().and_then(|()| self.collect(now));
        self.end_held_runs(now);
        self.end_long_logs(now);
        self.relieve_disk(room, now);
        self.count_shots(now);
        self.retreat(room, now);
        self.relieve_memory(room, now);
        self.raise_caps(room, now);
        secrets::clean(&self.root, |id| self.state.runs.get(&id).is_some_and(|r| !r.secrets.is_empty() && r.unfinished()));
        if room.disk_free >= self.config.reserve_disk {
            if let Err(e) = self.journal.set_aside() {
                self.log.trouble(Level::Warning, &e, now);
            }
        }
        self.clean(room, now);
        written?;

        let measured = self.measured(room);
        let mut decision = self.scheduler.decide(&self.state, &self.config, &measured, now);
        if !self.watch(&decision.start, now) {
            decision.start.retain(|s| !s.tentative);
        }
        self.waiting = decision.waiting;
        self.count(room, now);
        let mut events = Vec::new();
        for s in &decision.start {
            let attempt = self.state.runs[&s.run].entries[s.item as usize].attempts + 1;
            events.push(Event::Started { run: s.run, item: s.item, attempt, time: now, cap: s.cap, boot: self.boot.clone(), tentative: s.tentative });
        }
        self.record(&events)?;
        let (mut launches, mut failed) = (Vec::new(), Vec::new());
        for s in &decision.start {
            self.cleaned.remove(&s.run);
            let mut line = self.about("start", (s.run, s.item)).with("cap", s.cap);
            line.push_some("tentative", s.tentative.then_some(1));
            let line = line.with("memory_available", room.memory_available).with("disk_free", room.disk_free);
            self.note(s.run, Level::Info, &line, now);
            match self.prepare(s.run, s.item, s.cap) {
                Ok(launch) => launches.push(((s.run, s.item), launch)),
                Err(e) => failed.push(((s.run, s.item), e)),
            }
        }
        if !launches.is_empty() {
            let (keys, launches): (Vec<Key>, Vec<Launch>) = launches.into_iter().unzip();
            let results = self.launcher.start(&launches);
            failed.extend(keys.into_iter().zip(results).filter_map(|(k, r)| r.err().map(|e| (k, e))));
        }
        self.count_shots(now);
        // What the guard ended during its start is not a failure to start: the next round finds its end.
        failed.retain(|(key, _)| !self.ending.contains_key(key));
        failed.iter().try_for_each(|((run, item), e)| self.not_started(*run, *item, e, now))
    }

    /// Add this moment to the statistics.
    fn count(&mut self, room: Room, now: f64) {
        let mut m = Moment {
            memory_available: room.memory_available,
            disk_free: room.disk_free,
            jobs: 0,
            tentative: 0,
            memory_granted: 0,
            memory_used: self.used.values().map(|u| u.memory).sum(),
            cpus_granted: 0,
            cpu: std::mem::take(&mut self.cpu),
            waiting: &self.waiting,
            ai: self.ai.counts(),
        };
        for run in self.state.active() {
            for attempt in run.running().filter_map(|i| run.attempt(i)) {
                m.jobs += 1;
                m.tentative += usize::from(attempt.tentative);
                m.memory_granted += attempt.granted();
                m.cpus_granted += run.limits.cpus;
            }
        }
        self.statistics.moment(&m, now);
    }

    /// Delete old files (DESIGN.md, 2.6), but never the output of a finished item.
    fn clean(&mut self, room: Room, now: f64) {
        for d in self.cleaner.finished() {
            let line = Message::new("deleted_old_files").with("run", d.run);
            let mut line = line.with("failed_outputs", d.failed_outputs).with("logs", d.logs).with("size", d.size);
            line.push("rule", if self.shortage > 0 { "the disk is short of space" } else { "old" });
            self.note(d.run, Level::Info, &line, now);
        }
        if self.cleaner.busy() {
            return;
        }
        let short = room.disk_free < self.config.reserve_disk;
        // Not at once after the start: then there is more important work.
        let at = *self.clean_at.get_or_insert(now + CLEAN_PAUSE_SHORT);
        if now < at && !(short && at - now > CLEAN_PAUSE_SHORT) {
            if self.trash {
                self.trash = !self.cleaner.start(&self.root, Vec::new());
            }
            return;
        }
        self.shortage = if short { (self.shortage + 1).min(2) } else { 0 };
        self.clean_at = Some(now + if short { CLEAN_PAUSE_SHORT } else { CLEAN_PAUSE });
        self.clean_programs(now);
        let tasks = self.old_runs(now);
        let ids: Vec<(u64, usize)> = tasks.iter().map(|(t, passed)| (t.run, *passed)).collect();
        self.trash = !self.cleaner.start(&self.root, tasks.into_iter().map(|(t, _)| t).collect());
        if self.cleaner.busy() {
            self.cleaned.extend(ids);
        }
    }

    /// Runs with files to delete, and how many of the two times have passed.
    fn old_runs(&self, now: f64) -> Vec<(Task, usize)> {
        let (mut output, mut logs) = (self.config.keep_failed_output, self.config.keep_logs);
        if self.shortage >= 1 {
            output = output.min(KEEP_OUTPUT_SHORT);
        }
        if self.shortage >= 2 {
            logs = logs.min(KEEP_LOGS_SHORT);
        }
        let mut tasks = Vec::new();
        for run in self.state.runs.values().filter(|r| r.ended()) {
            let before = self.cleaned.get(&run.id).copied().unwrap_or(0);
            if before == 2 {
                continue;
            }
            let age = now - run.latest();
            let passed = usize::from(age > output) + usize::from(age > logs);
            if passed > before {
                let folder = run_folder(&self.root, run);
                tasks.push((Task { run: run.id, folder, outputs_before: now - output, logs_before: now - logs }, passed));
            }
        }
        tasks
    }

    /// A version is needed while something may still run with it. Failed items can be repeated as long as their output is
    /// kept; after that `retry` copies the program again if it is still the same.
    fn clean_programs(&mut self, now: f64) {
        let keep = if self.shortage > 0 { KEEP_OUTPUT_SHORT } else { self.config.keep_failed_output };
        let mut needed: HashSet<&str> = HashSet::new();
        for run in self.state.runs.values() {
            if run.unfinished() || ((run.failed > 0 || run.hold.is_some()) && now - run.latest() <= keep) {
                needed.extend(run.hash.as_deref());
                // An update does not change what already runs.
                needed.extend(run.running().filter_map(|i| run.attempt(i)?.hash.as_deref()));
            }
        }
        for hash in clean::programs(&self.root, |h| needed.contains(h)) {
            self.log.add(Level::Info, &Message::new("deleted_program_copy").with("program_hash", hash), now);
        }
    }

    /// Before work of an ended run starts again: its program must still be there.
    fn restore_program(&self, run: &Run) -> Result<(), Message> {
        let (Some(stored), Some(program)) = (&run.stored, run.template.program()) else { return Ok(()) };
        if Path::new(stored).exists() {
            return Ok(());
        }
        let again = self.copy(program, &run.directory, &run.environment).ok();
        if again.is_some_and(|p| p.stored.as_ref() == Some(stored)) {
            return Ok(());
        }
        let problem = format!("the copy of the program was deleted some time after {} ended, and {program} has changed", run.name);
        Err(error("program_deleted", problem, format!("First choose the program: batchli update {} --program {program}", run.name)))
    }

    /// Delete the files of an experiment. What it found stays: the results are in the journal.
    fn delete(&mut self, project: &str, name: &str, by: &str, m: &Message) -> Result<Message, Message> {
        let mut ids = self.state.generations(project, name).to_vec();
        let old = m.get("old") == Some("1");
        if old {
            ids.pop();
        }
        for id in &ids {
            let run = &self.state.runs[id];
            self.is_theirs(run, by, m)?;
            if !run.ended() {
                let problem = format!("version {} of {name} is still {}", run.generation, run.state_name());
                let other = if old || ids.len() < 2 { String::new() } else { format!(", or keep the newest: batchli delete {name} --old") };
                return Err(error("not_ended", problem, format!("First: batchli wait {name}{other}")));
            }
            if let Some(user) = self.state.active().find(|r| r.after.contains(id)) {
                let problem = format!("{} was submitted with --after {name} and may read its output", user.name);
                return Err(error("needed", problem, format!("First: batchli wait {}", user.name)));
            }
        }
        let mut deleted = 0;
        for id in &ids {
            let folder = run_folder(&self.root, &self.state.runs[id]);
            let found = clean::delete_run(&self.root, &folder).map_err(internal)?;
            deleted += u32::from(found);
            self.trash |= found;
        }
        let m = Message::new("deleted").with("name", name).with("versions_deleted", deleted);
        Ok(m.with("kept", "results and log").with("next", format!("batchli results {name}")))
    }

    fn measured(&self, room: Room) -> Measured {
        let used = self.used.iter().map(|(k, u)| (*k, u.memory)).collect();
        Measured { memory_available: room.memory_available, disk_free: room.disk_free, used }
    }

    /// Jobs that still run and that nobody has ended yet.
    fn can_end(&self, key: Key) -> bool {
        !self.unwritten.contains_key(&key) && !self.ending.contains_key(&key)
    }

    /// Whether a job that was ended for this cause has not disappeared yet. Its space must be free before another goes.
    fn still_ending(&self, cause: Cause) -> bool {
        self.ending.iter().any(|(k, c)| *c == cause && !self.unwritten.contains_key(k))
    }

    /// End a job for the sake of the computer, and note why.
    fn end_for(&mut self, key: Key, cause: Cause, line: &Message, now: f64) {
        self.note(key.0, Level::Critical, line, now);
        match self.unit_of(key).and_then(|u| self.launcher.kill(&u)) {
            Ok(()) => drop(self.ending.insert(key, cause)),
            // It is tried again in the next round.
            Err(e) => self.log.trouble(Level::Error, &e, now),
        }
    }

    /// Take over what the guard of the memory has ended.
    fn count_shots(&mut self, now: f64) {
        self.shots.extend(self.launcher.shots());
        if !self.shots.is_empty() {
            self.scheduler.pause_tentative(&self.config, now);
        }
        for s in std::mem::take(&mut self.shots) {
            // It may have ended in the meantime. Otherwise this tells why it does.
            if self.state.runs.get(&s.key.0).is_some_and(|r| r.attempt(s.key.1).is_some()) {
                self.ending.insert(s.key, Cause::NeedsRoom);
            }
            let line = self
                .about("end_tentative", s.key)
                .with("used", s.used)
                .with("memory_available", s.memory_available)
                .with("limit", self.config.least_free_memory)
                .with("rule", if s.stalled { "the youngest tentative job, because programs stall for want of memory" } else { "the youngest tentative job, because memory is short" });
            self.note(s.key.0, Level::Info, &line, now);
        }
    }

    /// Let the guard watch all jobs in lent memory, also those that are about to start. Returns whether it does: without it none
    /// may start.
    fn watch(&mut self, starts: &[Start], now: f64) -> bool {
        let mut jobs: Vec<(f64, Key, u32)> = Vec::new();
        for r in self.state.active() {
            jobs.extend(r.running().filter_map(|i| r.attempt(i).filter(|a| a.lent > 0).map(|a| (a.started, (r.id, i), a.number))));
        }
        let next = |s: &Start| self.state.runs[&s.run].entries[s.item as usize].attempts + 1;
        jobs.extend(starts.iter().filter(|s| s.tentative).map(|s| (now, (s.run, s.item), next(s))));
        jobs.sort_by(|a, b| b.0.total_cmp(&a.0).then(b.1.cmp(&a.1)));
        let leaves = |key: &Key| self.ending.contains_key(key) || self.unwritten.contains_key(key);
        let jobs: Vec<(Key, String, bool)> = jobs.into_iter().map(|(_, k, n)| (k, self.unit(k.0, k.1, n), leaves(&k))).collect();
        let watched = self.launcher.watch(&jobs);
        if !watched && self.config.tentative {
            self.config.tentative = false;
            self.log.trouble(Level::Error, "nobody watches the memory: no more tentative jobs until the service is restarted", now);
        }
        watched
    }

    /// End tentative jobs as soon as the others need the memory that was granted to them.
    fn retreat(&mut self, room: Room, now: f64) {
        let measured = self.measured(room);
        let leaving: HashSet<Key> = self.unwritten.keys().chain(self.ending.keys()).copied().collect();
        let ending = |run, item| leaving.contains(&(run, item));
        for key in self.scheduler.retreat(&self.state, &self.config, &measured, &ending, now) {
            let line = self
                .about("end_tentative", key)
                .with("used", self.used.get(&key).map_or(0, |u| u.memory))
                .with("used_by_all", measured.used.values().sum::<u64>())
                .with("memory_available", room.memory_available)
                .with("rule", "the youngest tentative job, because others need the memory");
            self.note(key.0, Level::Info, &line, now);
            match self.unit_of(key).and_then(|u| self.launcher.kill(&u)) {
                Ok(()) => drop(self.ending.insert(key, Cause::NeedsRoom)),
                Err(e) => self.log.trouble(Level::Error, &e, now),
            }
        }
    }

    /// Give jobs at their brake a larger cap, or take the brake off: then they end at their cap, or finish below it. A
    /// brake that stays on would only make them slow.
    fn raise_caps(&mut self, room: Room, now: f64) {
        self.released.retain(|k| self.used.contains_key(k));
        self.unset.retain(|k, _| self.used.contains_key(k));
        if !self.config.raise_caps {
            return;
        }
        let at_brake = |(k, u): (&Key, &Use)| {
            let run = self.state.runs.get(&k.0)?;
            let new = run.hold.is_none() && self.can_end(*k) && !self.unset.contains_key(k);
            (new && pressed(u.held, run.attempt(k.1)?.cap)).then_some(*k)
        };
        let mut jobs: Vec<Key> = self.used.iter().filter_map(at_brake).collect();
        jobs.sort_unstable();
        let raises = if jobs.is_empty() { Vec::new() } else { self.scheduler.raise(&self.state, &self.config, &self.measured(room), &jobs, now) };
        for r in raises {
            let key = (r.run, r.item);
            let Some(a) = self.state.runs[&r.run].attempt(r.item).cloned() else { continue };
            let event = Event::Raised { run: r.run, item: r.item, attempt: a.number, time: now, cap: r.cap, lent: r.lent };
            // What the journal does not know must not happen. The job may still end below its old cap.
            if let Err(e) = self.record(&[event]) {
                self.log.trouble(Level::Error, &e, now);
                break;
            }
            jobs.retain(|k| *k != key);
            self.released.remove(&key);
            self.unset.insert(key, 0);
            let line = self.about("raise_cap", key).with("from", a.cap).with("cap", r.cap).with("lent", r.lent);
            let line = line.with("used", self.used[&key].held).with("memory_available", room.memory_available);
            self.note(r.run, Level::Info, &line, now);
        }
        for key in jobs {
            if self.released.insert(key) {
                self.unset.insert(key, 0);
                let cap = self.state.runs[&key.0].attempt(key.1).map_or(0, |a| a.cap);
                let line = self.about("cannot_raise_cap", key).with("cap", cap).with("used", self.used[&key].held);
                let line = line.with("memory_available", room.memory_available);
                self.note(key.0, Level::Info, &line, now);
            }
        }
        self.set_limits(now);
    }

    fn set_limits(&mut self, now: f64) {
        let limit = |key: &Key| {
            let cap = self.state.runs.get(&key.0)?.attempt(key.1)?.cap;
            let brake = (!self.released.contains(key)).then(|| brake(cap));
            Some((*key, Limit { unit: self.unit_of(*key).ok()?, cap, brake }))
        };
        let (keys, limits): (Vec<Key>, Vec<Limit>) = self.unset.keys().filter(|k| self.can_end(**k)).filter_map(limit).unzip();
        if limits.is_empty() {
            return;
        }
        for (key, result) in keys.into_iter().zip(self.launcher.limit(&limits)) {
            let Err(e) = result else {
                self.unset.remove(&key);
                continue;
            };
            // The first time, the job may just have ended.
            let failures = self.unset.entry(key).or_insert(0);
            *failures += 1;
            if *failures > 1 {
                self.log.trouble(Level::Error, &e, now);
            }
        }
    }

    fn relieve_memory(&mut self, room: Room, now: f64) {
        let measured = self.measured(room);
        if self.scheduler.relieve(&self.state, &self.config, &measured, now).is_none() || self.still_ending(Cause::NeedsRoom) {
            return;
        }
        let victims: Vec<Key> =
            self.scheduler.victims(&self.state, &self.config).into_iter().filter(|k| self.can_end(*k)).collect();
        let Some(&key) = victims.first() else { return };
        let used = self.used.get(&key).copied().unwrap_or_default();
        let line = self
            .about("end_to_free_memory", key)
            .with("memory_available", room.memory_available)
            .with("limit", self.config.danger_memory)
            .with("used", used.memory)
            .with("candidates", victims.len())
            .with("rule", "most over its share, then the oldest generation, then the least work lost");
        self.end_for(key, Cause::NeedsRoom, &line, now);
    }

    fn running_jobs(&self) -> Vec<(Key, PathBuf)> {
        let folder = |r: &Run, i: u32| r.attempt(i).map(|a| ((r.id, i), attempt_folder(&self.root, r, i, a.number)));
        let all = self.state.active().flat_map(|r| r.running().filter_map(move |i| folder(r, i)));
        all.filter(|(k, _)| self.can_end(*k)).collect()
    }

    fn end_long_logs(&mut self, now: f64) {
        for (key, folder) in self.running_jobs() {
            let size = log_size(&folder);
            if size > self.config.log_limit {
                let line = self.about("end_for_log_size", key).with("size", size).with("limit", self.config.log_limit);
                self.end_for(key, Cause::LogLimit, &line, now);
            }
        }
    }

    /// When the disk is nearly full, end the job that has written the most, one at a time.
    fn relieve_disk(&mut self, room: Room, now: f64) {
        let limit = self.config.danger_disk;
        if room.disk_free >= limit || now - self.disk_checked < DISK_PAUSE || self.still_ending(Cause::DiskShort) {
            return;
        }
        self.disk_checked = now;
        let sizes: Vec<(u64, Key)> = self.running_jobs().into_iter().map(|(k, f)| (disk_size(&f), k)).collect();
        // To end jobs that have written little would not help: then something else fills the disk.
        match sizes.iter().max() {
            Some(&(size, key)) if size >= (limit / 100).max(1) => {
                let line = self
                    .about("end_to_free_disk", key)
                    .with("disk_free", room.disk_free)
                    .with("limit", limit)
                    .with("size", size)
                    .with("candidates", sizes.len())
                    .with("rule", "the largest output");
                self.end_for(key, Cause::DiskShort, &line, now);
            }
            _ => self.log.trouble(Level::Critical, "the disk is nearly full, and no job of Batchli is the reason", now),
        }
    }

    fn unit_of(&self, (run, item): Key) -> Result<String, String> {
        let attempt = self.state.runs.get(&run).and_then(|r| r.attempt(item)).ok_or("the job has ended")?;
        Ok(self.unit(run, item, attempt.number))
    }

    fn collect(&mut self, now: f64) -> Result<(), String> {
        let running: Vec<Key> = self.state.active().flat_map(|r| r.running().map(move |i| (r.id, i))).collect();
        self.used.retain(|k, _| running.contains(k));
        for key in running {
            if self.unwritten.contains_key(&key) {
                continue;
            }
            let run = &self.state.runs[&key.0];
            let Some(attempt) = run.attempt(key.1) else { continue };
            let folder = attempt_folder(&self.root, run, key.1, attempt.number);
            let unit = self.unit(key.0, key.1, attempt.number);
            let rebooted = attempt.boot != self.boot;
            let end = if rebooted {
                // Its unit is gone, but it may have finished before the computer went down.
                End { record: crate::job::Record::read(&folder), ..End::default() }
            } else {
                match self.launcher.observe(&unit, &folder) {
                    Observation::Running { memory, held, cpu } => {
                        let elapsed = now - attempt.started;
                        // What a job used before this service saw it was used at another time.
                        let first = Use { cpu: if elapsed > ADOPTED { cpu } else { 0.0 }, ..Use::default() };
                        let u = self.used.entry(key).or_insert(first);
                        self.cpu += (cpu - u.cpu).max(0.0);
                        u.profile.add(memory, elapsed);
                        *u = Use { memory, held, peak: u.peak.max(memory), cpu: u.cpu.max(cpu), ..*u };
                        continue;
                    }
                    Observation::Unknown(e) => {
                        self.log.trouble(Level::Error, &e, now);
                        continue;
                    }
                    Observation::Ended(end) => {
                        // The guard may have ended it after this round began.
                        for s in self.launcher.shots() {
                            self.ending.insert(s.key, Cause::NeedsRoom);
                            self.shots.push(s);
                        }
                        end
                    }
                }
            };
            let used = self.used.get(&key).copied().unwrap_or_default();
            match self.ended(run, key.1, &folder, &end, used, rebooted, now) {
                Ok(event) => drop(self.unwritten.insert(key, (event, unit, folder))),
                // One job with a problem must not hold up the others.
                Err(e) => self.log.trouble(Level::Error, &e, now),
            }
        }
        let events: Vec<Event> = self.unwritten.values().map(|(e, _, _)| e.clone()).collect();
        self.record(&events)?;
        let recorded = std::mem::take(&mut self.unwritten);
        if !recorded.is_empty() {
            self.launcher.forget(&recorded.values().map(|(_, unit, _)| unit.clone()).collect::<Vec<_>>());
        }
        for (key, (event, _, folder)) in recorded {
            self.ending.remove(&key);
            self.told.remove(&key);
            self.deaf.remove(&key);
            let used = self.used.remove(&key);
            self.trash |= clean::discard(&self.root, &folder.join("tmp"));
            if let Event::Ended(e) = event {
                if let Some(used) = used {
                    self.cpu += (e.cpu - used.cpu).max(0.0);
                    self.statistics.job(key, e.attempt, &used.profile, now);
                }
                if e.cause == Cause::Ok {
                    // Checkpoints are of no use to a finished item.
                    self.trash |= clean::discard(&self.root, &folder.with_file_name("state"));
                }
                if e.cause == Cause::DiskShort {
                    // The unfinished output of a failed attempt is what the space was needed from.
                    let _ = fs::remove_dir_all(folder.join("output.partial"));
                }
                let mut line = self.about("end", key).with("cause", e.cause);
                push_end(&mut line, e.code, e.signal);
                let line = line.with("elapsed", e.elapsed).with("cpu", e.cpu).with("peak_memory", e.peak);
                let line = line.with("run_state", self.state.runs[&key.0].state_name());
                self.note(key.0, Level::Info, &line, now);
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn ended(&self, run: &Run, item: u32, folder: &Path, end: &End, used: Use, rebooted: bool, now: f64) -> Result<Event, String> {
        let attempt = run.attempt(item).ok_or("not running")?;
        let record = end.record.clone().unwrap_or_default();
        let ours = self.ending.get(&(run.id, item)).copied().or(run.hold.as_ref().map(|_| Cause::OnRequest));
        // The kernel was faster than this service, or the job reached its own cap. Its next attempt, which is not
        // tentative, will show which: nothing is learned from this one.
        // One with a lent part was at its own cap if it was seen near it.
        let peak = used.peak.max(record.peak);
        let unclear = attempt.tentative || (attempt.lent > 0 && peak < brake(attempt.cap) / 10 * 9);
        let ours = ours.or((unclear && end.memory_kill).then_some(Cause::NeedsRoom));
        let mut cause = classify(&Evidence {
            exit: record.exit,
            memory_kill: end.memory_kill,
            timed_out: end.timed_out,
            rebooted,
            ended_by_us: ours,
            signalled: record.signal.is_some(),
        });
        // Without a record the first process of the job is gone too. The kernel, for memory, and the service end a whole
        // job with SIGKILL.
        let all_ended = end.record.is_none() && (end.memory_kill || ours.is_some());
        let signal = record.signal.or(all_ended.then_some(libc::SIGKILL));
        let mut reports = Reports::default();
        // The end of a very long log is enough: the last value of a key counts.
        for name in ["stderr", "reports"] {
            if let Ok((text, _)) = tail(&folder.join(name), 64 << 20) {
                reports.add_text(&text);
            }
        }
        if cause == Cause::Ok {
            let (partial, done) = (folder.join("output.partial"), folder.join("output"));
            if !done.exists() {
                if let Err(e) = fs::rename(&partial, &done) {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        return Err(format!("{}: {e}", partial.display()));
                    }
                    // The program removed its own output directory: that is not a finished item.
                    cause = Cause::Error;
                }
            }
        }
        // The program's own record says when it ended, also when the service was not there to see it.
        let ended = fs::metadata(folder.join("exit")).and_then(|m| m.modified()).ok();
        let ended = ended.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(now, |d| d.as_secs_f64().min(now));
        Ok(Event::Ended(Box::new(Ended {
            run: run.id,
            item,
            attempt: attempt.number,
            time: now,
            cause,
            code: record.exit.or(record.signal.map(|s| 128 + s)),
            signal,
            peak: peak.min(attempt.cap),
            elapsed: (ended - attempt.started).max(0.0),
            cpu: used.cpu.max(record.cpu),
            progress: ["done", "checkpoint"].iter().any(|k| reports.protocol.contains_key(*k)),
            most: self.config.most(&run.project),
            values: reports.values,
        })))
    }

    /// Runs that were stopped or killed: tell their jobs once. After a restart of the service this happens again.
    fn end_held_runs(&mut self, now: f64) {
        let mut todo: Vec<(Key, bool)> = Vec::new();
        for run in self.state.active() {
            if let Some(hold) = &run.hold {
                todo.extend(run.running().map(|i| ((run.id, i), hold.kill)));
            }
        }
        for (key, kill) in todo {
            self.end_on_request(key, kill, now);
        }
    }

    fn end_on_request(&mut self, key: Key, kill: bool, now: f64) {
        if self.unwritten.contains_key(&key) || !self.told.insert(key) {
            return;
        }
        self.ending.insert(key, Cause::OnRequest);
        let done = self.unit_of(key).and_then(|u| if kill { self.launcher.kill(&u) } else { self.launcher.stop(&u) });
        if let Err(e) = done {
            // It has probably just ended. If not, it is told again in the next round.
            self.told.remove(&key);
            let times = self.deaf.entry(key).or_insert(0);
            *times += 1;
            if *times == DEAF {
                let line = self.about("cannot_end", key).with("problem", e);
                self.note(key.0, Level::Error, &line, now);
            }
        }
    }

    /// Stop or kill a run. The jobs are ended also when the journal cannot be written: that may be the only way to get
    /// space on the disk again.
    fn hold(&mut self, run: u64, kill: bool, by: String, reason: String, now: f64) -> Result<(), Message> {
        let event = Event::Held { run, kill, by, reason, time: now };
        let Err(e) = self.record(std::slice::from_ref(&event)) else {
            self.end_held_runs(now);
            return Ok(());
        };
        self.holds.push(event);
        // A kill also reaches jobs that were only asked to stop.
        let running: Vec<Key> = self.state.runs[&run].running().map(|i| (run, i)).collect();
        for key in running {
            if kill {
                self.told.remove(&key);
            }
            self.end_on_request(key, kill, now);
        }
        let problem = format!("the jobs are being ended, but this could not be written down yet: {e}");
        Err(error("not_recorded", problem, "Free some disk space. Nothing starts until Batchli has written it down"))
    }

    fn write_holds(&mut self) -> Result<(), String> {
        if !self.holds.is_empty() {
            self.record(&self.holds.clone())?;
            self.holds.clear();
        }
        Ok(())
    }

    /// Write the files that a job needs.
    fn prepare(&self, run: u64, item: u32, cap: u64) -> Result<Launch, String> {
        let run = &self.state.runs[&run];
        let (attempt, tentative) = run.attempt(item).map(|a| (a.number, a.tentative)).ok_or("not started")?;
        let folder = attempt_folder(&self.root, run, item, attempt);
        let state = item_folder(&self.root, run, item).join("state");
        let (output, temporary) = (folder.join("output.partial"), folder.join("tmp"));
        for f in [&state, &output, &temporary] {
            at(f, fs::create_dir_all(f))?;
        }
        let mut command = run.command(item)?;
        if let (Some(stored), false) = (&run.stored, run.template.is_shell()) {
            command[0] = stored.clone();
        }
        let mut environment = run.environment.clone();
        let mut set = |key: &str, value: String| {
            environment.retain(|(k, _)| k != key);
            environment.push((key.to_string(), value));
        };
        let path = |p: &Path| p.display().to_string();
        set("BATCHLI_JOB", format!("{}/{}", run.name, run.entries[item as usize].item.text()));
        // So that the gate of the AI model knows for whom a program asks.
        set("BATCHLI_PROJECT", run.project.clone());
        set("BATCHLI_SUBMITTER", run.submitter.clone());
        set("BATCHLI_OUTPUT_DIR", path(&output));
        set("BATCHLI_STATE", path(&state));
        set("BATCHLI_REPORTS", path(&folder.join("reports")));
        set("BATCHLI_SEED", item_seed(&run.entries[item as usize].item.key).to_string());
        set("TMPDIR", path(&temporary));
        for key in ["OMP_NUM_THREADS", "RAYON_NUM_THREADS", "OPENBLAS_NUM_THREADS", "MKL_NUM_THREADS", "CARGO_BUILD_JOBS"] {
            set(key, run.limits.cpus.to_string());
        }
        if let Some(tools) = &self.tools {
            let old = run.environment.iter().find(|(k, _)| k == "PATH").map_or("/usr/bin:/bin", |(_, v)| v);
            set("PATH", format!("{old}:{}", tools.display()));
        }
        let secrets = (!run.secrets.is_empty()).then(|| secrets::path(&self.root, run.id));
        let wake = Some(wake::path(&self.root));
        let order = Order { directory: run.directory.clone().into(), command, environment, secrets, wake };
        write_whole(&folder.join("order"), order.encode().as_bytes(), false)?;
        Ok(Launch { unit: self.unit(run.id, item, attempt), folder, cap, brake: self.config.raise_caps.then(|| brake(cap)), timeout: run.limits.timeout, tentative })
    }

    fn not_started(&mut self, run: u64, item: u32, problem: &str, now: f64) -> Result<(), String> {
        let line = self.about("did_not_start", (run, item)).with("problem", problem);
        self.note(run, Level::Error, &line, now);
        let r = &self.state.runs[&run];
        let attempt = r.attempt(item).ok_or("not started")?.number;
        let folder = attempt_folder(&self.root, r, item, attempt);
        let _ = fs::write(folder.join("stderr"), format!("batchli: the job did not start: {problem}\n"));
        let most = self.config.most(&r.project);
        self.record(&[Event::Ended(Box::new(Ended {
            run,
            item,
            attempt,
            time: now,
            cause: Cause::NotStarted,
            code: None,
            signal: None,
            peak: 0,
            elapsed: 0.0,
            cpu: 0.0,
            progress: false,
            most,
            values: BTreeMap::new(),
        }))])
    }

    // Requests.

    pub fn handle(&mut self, m: &Message, now: f64) -> Answer {
        if m.verb == "mistake" {
            // The client refused it. Only the statistics want to know.
            self.statistics.mistake(m.get("submitter"), None, m.get("problem").unwrap_or(""), now);
            return Answer::Now(Message::new("noted"));
        }
        let answer = self.answer(m, now);
        match &answer {
            Ok(_) => self.statistics.request(&m.verb),
            Err(e) => self.statistics.mistake(m.get("submitter"), Some(&m.verb), e.get("problem").unwrap_or(""), now),
        }
        if ["run", "rerun", "update", "retry", "stop", "resume", "kill", "promote", "delete"].contains(&m.verb.as_str()) {
            self.note_request(m, &answer, now);
        }
        answer.unwrap_or_else(Answer::Now)
    }

    /// Who changed what, or tried to.
    fn note_request(&mut self, m: &Message, answer: &Result<Answer, Message>, now: f64) {
        let mut line = Message::new("request").with("verb", &m.verb);
        line.push_some("by", m.get("submitter"));
        line.push_some("project", m.get("project"));
        let reply = match answer {
            Ok(Answer::Now(reply)) | Err(reply) => Some(reply),
            Ok(Answer::Later(_)) => None,
        };
        line.push_some("name", reply.and_then(|r| r.get("name")).or(m.get("name")).map(short));
        // By its number, so that `logs` finds it.
        let run = m.get("project").zip(line.get("name")).and_then(|(p, n)| self.state.newest(p, n)).map(|r| r.id);
        line.push_some("run", run);
        for key in ["program", "reason"] {
            line.push_some(key, m.get(key).map(short));
        }
        // Not by the name of the option: agents must not learn here how to get around the protection of others' work.
        line.push_some("overruled_owner", m.get("force"));
        line.push("result", reply.and_then(|r| r.get("error")).unwrap_or("ok"));
        match run {
            Some(run) => self.note(run, Level::Info, &line, now),
            None => self.log.add(Level::Info, &line, now),
        }
    }

    fn answer(&mut self, m: &Message, now: f64) -> Result<Answer, Message> {
        let bad = |e: String| error("bad_request", e, "The client and the service may have different versions");
        if m.verb == "status" {
            let mut reply = digest::status(&self.state, &self.waiting, now);
            // `next=` stays the last line.
            let last = reply.fields.len().saturating_sub(1);
            reply.fields.splice(last..last, self.ai.describe(now));
            return Ok(Answer::Now(reply));
        }
        if m.verb == "look" {
            return self.look(m.number("run").map_err(bad)?).map(Answer::Now);
        }
        let project = m.need("project").map_err(bad)?.to_string();
        let by = m.need("submitter").map_err(bad)?.to_string();
        if m.verb == "run" {
            return self.submit(m, project, by, now).map(Answer::Now);
        }
        let name = m.need("name").map_err(bad)?.to_string();
        let run = match m.parse::<u64>("run").map_err(bad)? {
            // Somebody chose this version from a list. By then the name may belong to a newer one.
            Some(id) if self.state.runs.get(&id).is_some_and(|r| r.project == project && r.name == name) => id,
            Some(id) => return Err(bad(format!("run {id} is not {name}"))),
            None => self.find(&project, &name)?.id,
        };
        if m.verb == "delete" {
            return self.delete(&project, &name, &by, m).map(Answer::Now);
        }
        match m.verb.as_str() {
            "results" => Ok(Answer::Now(self.results(run, now))),
            // `wait` keeps to this version, also when it has to ask again after a restart.
            "find" => Ok(Answer::Now(Message::new("found").with("run", run))),
            "wait" => {
                let count = m.parse("count").map_err(bad)?;
                let timeout: Option<f64> = m.parse("timeout").map_err(bad)?;
                Ok(Answer::Later(Waiter { run, count, deadline: timeout.map(|t| now + t) }))
            }
            "logs" => self.logs(run, m.get("item"), now).map(Answer::Now),
            "stop" | "kill" => {
                self.may_change(run, &by, m)?;
                let kill = m.verb == "kill";
                let r = &self.state.runs[&run];
                // Stopped work could still go on, so to kill it is a change.
                let stopped = kill && r.ended() && r.unfinished();
                if stopped {
                    self.not_ended_by_human(run, &by)?;
                    self.is_theirs(r, &by, m)?;
                }
                if stopped || !r.ended() {
                    let reason = m.get("reason").unwrap_or("").to_string();
                    self.hold(run, kill, by, reason, now)?;
                }
                Ok(Answer::Now(self.results(run, now)))
            }
            "resume" => {
                self.may_change(run, &by, m)?;
                self.not_ended_by_human(run, &by)?;
                if self.state.runs[&run].killed() && by != "human" {
                    let hint = format!("To start again from the beginning: batchli rerun {name}");
                    return Err(error("killed", format!("{name} was {}, which is for good", self.state.runs[&run].state_name()), hint));
                }
                let r = &self.state.runs[&run];
                if !r.secrets.is_empty() && r.killed() && r.waiting() > 0 {
                    // Only a human gets here. The values were deleted when the run was killed.
                    let hint = format!("batchli rerun {name}{}", missing(&r.secrets));
                    return Err(error("needs_env", "the values given with --env were deleted".to_string(), hint));
                }
                if self.state.runs[&run].hold.is_some() {
                    if !self.state.runs[&run].ended() {
                        return Err(error("stopping", format!("{name} is still stopping"), format!("Try again after: batchli wait {name}")));
                    }
                    self.restore_program(&self.state.runs[&run])?;
                    self.record(&[Event::Resumed { run, by, time: now }]).map_err(internal)?;
                }
                Ok(Answer::Now(self.results(run, now)))
            }
            "promote" => {
                if by != "human" {
                    let hint = "Work starts as soon as its turn comes. Ask the human if it is urgent";
                    return Err(error("only_human", "only a human decides which work goes before that of others", hint));
                }
                let (r, on) = (&self.state.runs[&run], m.get("on") != Some("0"));
                if on && (r.waiting() == 0 || r.hold.is_some()) {
                    return Err(error("not_waiting", format!("nothing of {name} waits"), format!("See: batchli results {name}")));
                }
                if let Some(first) = self.state.blocker(r).filter(|_| on) {
                    let problem = format!("{name} starts after {}", first.name);
                    return Err(error("starts_after", problem, format!("Promote that one: batchli promote {}", first.name)));
                }
                if on || r.promoted.is_some() {
                    self.record(&[Event::Promoted { run, on, by, time: now }]).map_err(internal)?;
                }
                Ok(Answer::Now(self.results(run, now)))
            }
            "retry" => {
                self.may_change(run, &by, m)?;
                self.not_ended_by_human(run, &by)?;
                let r = &self.state.runs[&run];
                if r.failed > 0 {
                    let hint = format!("batchli retry {name} --failed");
                    let values = self.secrets_of(r, m, &hint)?;
                    self.restore_program(r)?;
                    secrets::write(&self.root, run, &values).map_err(internal)?;
                    self.record(&[Event::Retried { run, by, time: now }]).map_err(internal)?;
                }
                Ok(Answer::Now(self.results(run, now)))
            }
            "update" => {
                self.may_change(run, &by, m)?;
                self.not_ended_by_human(run, &by)?;
                let program = self.absolute(run, m).map_err(bad)?.ok_or_else(|| bad("program= is missing".into()))?;
                let r = &self.state.runs[&run];
                let mut template = r.template.clone();
                let hint = "Submit the changed command with: batchli run";
                template.replace_program(&program).map_err(|e| error("shell_line", e, hint))?;
                let copy = self.copy(&program, &r.directory, &r.environment)?;
                let event = Event::Updated { run, by, program, stored: copy.stored, hash: copy.hash, time: now };
                self.record(&[event]).map_err(internal)?;
                Ok(Answer::Now(self.results(run, now)))
            }
            "rerun" => {
                self.not_ended_by_human(run, &by)?;
                let program = self.absolute(run, m).map_err(bad)?;
                let r = &self.state.runs[&run];
                self.same_owner(r, &by)?;
                let mut template = r.template.clone();
                if let Some(program) = &program {
                    let hint = "Submit the changed command with: batchli run";
                    template.replace_program(program).map_err(|e| error("shell_line", e, hint))?;
                }
                let copy = match template.program() {
                    Some(p) => self.copy(p, &r.directory, &r.environment)?,
                    None => programs::Program::default(),
                };
                let values = self.secrets_of(r, m, &format!("batchli rerun {name}"))?;
                let items = if r.has_items { r.entries.iter().map(|e| e.item.columns.clone()).collect() } else { vec![] };
                let submission = Submission {
                    run: self.state.next_id(),
                    project,
                    name,
                    submitter: by,
                    directory: r.directory.clone(),
                    template,
                    stored: copy.stored,
                    hash: copy.hash,
                    items,
                    limits: r.limits.clone(),
                    after: vec![],
                    environment: r.environment.clone(),
                    secrets: values.iter().map(|(k, _)| k.clone()).collect(),
                    time: now,
                };
                self.add(submission, &values, now).map(Answer::Now)
            }
            other => Err(bad(format!("unknown request {other:?}"))),
        }
    }

    /// The program of an update as an absolute path: the run may have been submitted from another directory.
    fn absolute(&self, run: u64, m: &Message) -> Result<Option<String>, String> {
        let Some(program) = m.get("program") else { return Ok(None) };
        let directory = m.need("directory")?;
        if !program.contains('/') || directory == self.state.runs[&run].directory {
            return Ok(Some(program.to_string()));
        }
        Ok(Some(Path::new(directory).join(program).display().to_string()))
    }

    fn copy(&self, program: &str, directory: &str, environment: &[(String, String)]) -> Result<programs::Program, Message> {
        let search = environment.iter().find(|(k, _)| k == "PATH").map_or("/usr/bin:/bin", |(_, v)| v);
        programs::store(&self.root, program, Path::new(directory), search)
            .map_err(|e| error("program", e, "Build the program first, and check its path"))
    }

    fn find(&self, project: &str, name: &str) -> Result<&Run, Message> {
        if let Some(run) = self.state.newest(project, name) {
            return Ok(run);
        }
        let mut elsewhere: Vec<&str> = self.state.runs.values().filter(|r| r.name == name).map(|r| r.project.as_str()).collect();
        elsewhere.dedup();
        let hint = match elsewhere.last() {
            Some(other) => format!("There is one in another project. First: cd {}", batchli_core::items::quote(other)),
            None => "See the names with: batchli status".into(),
        };
        Err(error("no_such_name", format!("there is no run {name:?} in the project {project}"), hint))
    }

    fn same_owner(&self, run: &Run, by: &str) -> Result<(), Message> {
        if by == "human" || run.submitter == by || run.ended() {
            return Ok(());
        }
        // No mention of --force: a refusal that protects somebody else's work must not teach how to get around it.
        let hint = "Use another --name for your own work, or ask the human";
        Err(error("not_yours", format!("{} belongs to {}", run.name, run.submitter), hint))
    }

    /// For what cannot be undone: the work of others is protected also after it has ended.
    fn is_theirs(&self, run: &Run, by: &str, m: &Message) -> Result<(), Message> {
        if by == "human" || run.submitter == by || m.get("force") == Some("1") {
            return Ok(());
        }
        let problem = format!("version {} of {} belongs to {}", run.generation, run.name, run.submitter);
        Err(error("not_yours", problem, "Ask the human"))
    }

    fn may_change(&self, run: u64, by: &str, m: &Message) -> Result<(), Message> {
        if m.get("force") == Some("1") {
            return Ok(());
        }
        self.same_owner(&self.state.runs[&run], by)
    }

    fn not_ended_by_human(&self, run: u64, by: &str) -> Result<(), Message> {
        let run = &self.state.runs[&run];
        match &run.hold {
            Some(hold) if hold.by == "human" && by != "human" => {
                let reason = if hold.reason.is_empty() { String::new() } else { format!(": {}", hold.reason) };
                let problem = format!("a human ended {}{reason}", run.name);
                Err(error("ended_by_human", problem, "Do not submit it again. Ask the human"))
            }
            _ => Ok(()),
        }
    }

    fn submit(&mut self, m: &Message, project: String, by: String, now: f64) -> Result<Message, Message> {
        let bad = |e: String| error("bad_request", e, "The client and the service may have different versions");
        let template = read_template(m).map_err(bad)?;
        let limits = read_limits(m).map_err(bad)?;
        let directory = m.need("directory").map_err(bad)?.to_string();
        let name = m.get("name").map_or_else(|| template.name(), str::to_string);
        check_name(&name).map_err(bad)?;
        let items: Vec<Vec<String>> = m.all("item").map(|i| i.split(COLUMN).map(str::to_string).collect()).collect();
        for (i, columns) in items.iter().enumerate() {
            let item = Item { columns: columns.clone(), key: String::new() };
            template.fill(&item, i + 1).map_err(|e| error("item", e, "Check the items with: batchli run --dry-run"))?;
        }
        self.fits(&limits, &project)?;
        let waiting: usize = self.state.active().filter(|r| r.project == project).map(Run::waiting).sum();
        if waiting + items.len() > MAX_ITEMS {
            let problem = format!("the project has {waiting} waiting items, and the limit is {MAX_ITEMS}");
            return Err(error("too_many_items", problem, "Wait for some of them, or stop old runs"));
        }
        let (environment, values) = (pairs(m, "env"), pairs(m, "secret"));
        let mut after = Vec::new();
        for other in m.all("after") {
            after.push(self.find(&project, other)?.id);
        }
        let copy = match template.program() {
            Some(program) => self.copy(program, &directory, &environment)?,
            None => programs::Program::default(),
        };

        if let Some(old) = self.state.newest(&project, &name) {
            let id = old.id;
            self.not_ended_by_human(id, &by)?;
            self.same_owner(old, &by)?;
            let same = old.template == template && old.directory == directory && old.has_items != items.is_empty();
            if same && !old.ended() && old.hold.is_none() {
                let before = old.entries.len();
                let changed = old.hash != copy.hash;
                if old.has_items {
                    let have: HashSet<String> = old.entries.iter().map(|e| e.item.text()).collect();
                    if items.iter().any(|i| !have.contains(&i.join(" "))) {
                        self.record(&[Event::Extended { run: id, by, items, time: now }]).map_err(internal)?;
                    }
                }
                let mut reply = self.submitted(id, now);
                reply.push("attached", 1);
                reply.push("added_items", self.state.runs[&id].entries.len() - before);
                if changed {
                    let notice = format!(
                        "The program has changed, but the running work still uses the old one. A fix: batchli update {name} \
                         --program PROGRAM. A version to compare: batchli rerun {name}"
                    );
                    reply.push("notice", notice);
                }
                return Ok(reply);
            }
        }
        let submission = Submission {
            run: self.state.next_id(),
            project,
            name,
            submitter: by,
            directory,
            template,
            stored: copy.stored,
            hash: copy.hash,
            items,
            limits,
            after,
            environment,
            secrets: values.iter().map(|(k, _)| k.clone()).collect(),
            time: now,
        };
        self.add(submission, &values, now)
    }

    fn fits(&self, limits: &batchli_core::arguments::Limits, project: &str) -> Result<(), Message> {
        let most = self.config.most(project);
        let too_large = |what: &str, asked: u64, have: u64, option: &str| {
            let problem = format!("{asked} {what} asked for, but a job of this project may use at most {have}");
            Err(error("too_large", problem, format!("Ask for less with {option}, or ask the human")))
        };
        match limits.memory {
            Some(memory) if memory > most => return too_large("bytes of memory", memory, most, "--mem"),
            _ => {}
        }
        if limits.cpus > self.config.pool_cpus {
            return too_large("cpus", limits.cpus.into(), self.config.pool_cpus.into(), "--cpus");
        }
        if limits.gpus > self.config.gpus {
            return too_large("gpus", limits.gpus.into(), self.config.gpus.into(), "--gpus");
        }
        Ok(())
    }

    /// The values of `--env` for work that starts again: those given now, and otherwise those still kept.
    fn secrets_of(&self, run: &Run, m: &Message, command: &str) -> Result<secrets::Values, Message> {
        let mut values = pairs(m, "secret");
        let kept = secrets::read(&secrets::path(&self.root, run.id)).unwrap_or_default();
        let new: HashSet<String> = values.iter().map(|(k, _)| k.clone()).collect();
        values.extend(kept.into_iter().filter(|(k, _)| !new.contains(k)));
        let lost: Vec<String> = run.secrets.iter().filter(|n| !values.iter().any(|(k, _)| k == *n)).cloned().collect();
        if lost.is_empty() {
            return Ok(values);
        }
        let problem = format!("the values of {} were deleted when the run ended", lost.join(", "));
        Err(error("needs_env", problem, format!("Give them again: {command}{}", missing(&lost))))
    }

    fn add(&mut self, submission: Submission, values: &[(String, String)], now: f64) -> Result<Message, Message> {
        let id = submission.run;
        // Before the journal: a run in the journal must have its values. A file without a run is deleted.
        secrets::write(&self.root, id, values).map_err(internal)?;
        self.record(&[Event::Submitted(Box::new(submission))]).map_err(internal)?;
        Ok(self.submitted(id, now))
    }

    fn submitted(&self, id: u64, now: f64) -> Message {
        let run = &self.state.runs[&id];
        let digest = digest::results(&self.state, run, None, now);
        let mut m = Message::new("submitted").with("run", id).with("name", &run.name).with("generation", run.generation);
        m.push("state", run.state_name());
        if run.has_items {
            m.push("total", run.entries.len());
        }
        if let Some(item) = run.first_waiting() {
            m.push("memory_cap", cap(&self.state, &self.config, run, item));
        }
        m.push("next", digest.get("next").unwrap_or("batchli status"));
        m
    }

    fn results(&self, id: u64, now: f64) -> Message {
        let run = &self.state.runs[&id];
        let mut m = digest::results(&self.state, run, self.waiting.get(&id).copied(), now);
        if let Some(b) = self.state.blocker(run).filter(|b| !run.ended() && b.ended() && b.hold.is_some()) {
            // To wait for it would be in vain.
            m.fields.retain(|(k, _)| k != "next");
            m.push("next", format!("It cannot start, because {} was {}. See: batchli logs {}", b.name, b.state_name(), b.name));
        }
        if run.has_items {
            let folder = run_folder(&self.root, run);
            let path = folder.join("results.tsv");
            let written = fs::create_dir_all(&folder)
                .map_err(|e| e.to_string())
                .and_then(|()| write_whole(&path, digest::table(run).as_bytes(), false));
            match written {
                // Before `next`, which is always last.
                Ok(()) => m.fields.insert(m.fields.len() - 1, ("rows".into(), path.display().to_string())),
                Err(e) => m.fields.insert(m.fields.len() - 1, ("notice".into(), format!("no table was written: {e}"))),
            }
        }
        m
    }

    fn logs(&self, id: u64, item: Option<&str>, now: f64) -> Result<Message, Message> {
        let run = &self.state.runs[&id];
        let index = match item {
            Some(text) => run.find_item(text).ok_or_else(|| {
                let hint = format!("The first item is {:?}. All are in the table of: batchli results {}", run.entries[0].item.text(), run.name);
                error("no_such_item", format!("{} has no item {text:?}", run.name), hint)
            })?,
            None if !run.has_items => 0,
            None => {
                let mut m = Message::new("logs");
                self.push_failures(&mut m, run);
                self.push_history(&mut m, id, None);
                // The most useful item to look at next is one that failed.
                let failed = run.entries.iter().find(|e| matches!(e.status, batchli_core::state::Status::Failed(_)));
                let item = failed.unwrap_or(&run.entries[0]).item.text();
                m.push("next", format!("batchli logs {} {}", run.name, batchli_core::items::quote(&item)));
                return Ok(m);
            }
        };
        let entry = &run.entries[index as usize];
        if entry.attempts == 0 {
            let mut m = self.results(id, now);
            let next = m.fields.iter().position(|(k, _)| k == "next").map(|i| m.fields.remove(i));
            m.fields.insert(0, ("not_started".into(), "1".into()));
            self.push_history(&mut m, id, Some(&short(&entry.item.text())));
            m.fields.extend(next);
            return Ok(m);
        }
        let folder = attempt_folder(&self.root, run, index, entry.attempts);
        let output = folder.join(if folder.join("output").exists() { "output" } else { "output.partial" });
        let mut m = Message::new("logs").with("folder", folder.display());
        if output.exists() {
            m.push("output", output.display());
        }
        if !folder.join("order").exists() {
            m.push("notice", "the files of this attempt were deleted, because they were old or on request");
        }
        m.push("attempt", entry.attempts);
        if let (Some(last), None) = (&entry.last, run.attempt(index)) {
            m.push("cause", last.cause);
            push_end(&mut m, last.code, last.signal);
            if last.cause == Cause::MemoryCap {
                m.push("peak_memory", last.peak);
            }
        }
        let earlier = (1..entry.attempts).rev().take(3).map(|a| attempt_folder(&self.root, run, index, a));
        earlier.filter(|f| f.exists()).for_each(|f| m.push("earlier_attempt", f.display()));
        self.push_history(&mut m, id, Some(&short(&entry.item.text())));
        Ok(m)
    }

    /// The failed items, grouped by cause and by the last line that they wrote to stderr.
    fn push_failures(&self, m: &mut Message, run: &Run) {
        let mut groups: Vec<(String, String, Vec<String>)> = Vec::new();
        let failed = run.entries.iter().enumerate().filter(|(_, e)| matches!(e.status, batchli_core::state::Status::Failed(_)));
        for (i, entry) in failed.take(FAILURES) {
            let folder = attempt_folder(&self.root, run, i as u32, entry.attempts);
            let line = tail(&folder.join("stderr"), 4096).map(|(text, _)| last_line(&text)).unwrap_or_default();
            let exit = match entry.last.as_ref().map(|l| (l.signal, l.code)) {
                Some((Some(s), _)) => format!(" signal={}", signal_name(s)),
                Some((None, Some(c))) => format!(" exit={c}"),
                _ => String::new(),
            };
            let batchli_core::state::Status::Failed(cause) = entry.status else { continue };
            let what = format!("cause={cause}{exit} last_line={line}");
            // Messages that differ only in numbers are of one kind.
            let kind: String = what.chars().filter(|c| !c.is_ascii_digit()).collect();
            let item = batchli_core::items::quote(&short(&entry.item.text()));
            match groups.iter_mut().find(|g| g.0 == kind) {
                Some(group) => group.2.push(item),
                None => groups.push((kind, what, vec![item])),
            }
        }
        groups.sort_by_key(|g| std::cmp::Reverse(g.2.len()));
        for (_, what, items) in groups.iter().take(HISTORY) {
            let more = if items.len() > 5 { " ..." } else { "" };
            m.push("failure", format!("items={} {what} [{}{more}]", items.len(), items[..items.len().min(5)].join(" ")));
        }
        if groups.len() > HISTORY {
            m.push("more_kinds_of_failure", groups.len() - HISTORY);
        }
        if run.failed as usize > FAILURES {
            m.push("failures_not_examined", run.failed as usize - FAILURES);
        }
    }

    fn push_history(&self, m: &mut Message, run: u64, item: Option<&str>) {
        let (lines, omitted) = Log::history(&run_folder(&self.root, &self.state.runs[&run]), item, HISTORY);
        if omitted > 0 {
            m.push("history_omitted", omitted);
        }
        lines.iter().for_each(|l| m.push("history", l));
        m.push("log", run_folder(&self.root, &self.state.runs[&run]).join("log").display());
    }

    /// For a client that shows the output of a single command while it runs.
    fn look(&self, id: u64) -> Result<Message, Message> {
        let run = self.state.runs.get(&id).ok_or_else(|| error("no_such_run", format!("there is no run {id}"), "batchli status"))?;
        let entry = &run.entries[0];
        let mut m = Message::new("look").with("state", run.state_name()).with("ended", u8::from(run.ended()));
        if entry.attempts > 0 {
            m.push("folder", attempt_folder(&self.root, run, 0, entry.attempts).display());
        }
        if let Some(reason) = self.waiting.get(&id).filter(|_| run.running().len() == 0) {
            m.push("waiting_for", reason.text());
        }
        if run.ended() {
            m.push_some("cause", entry.last.as_ref().map(|l| l.cause));
            // The client ends with this code itself, also after a signal.
            m.push_some("exit", entry.last.as_ref().and_then(|l| l.code));
            m.push_some("signal", entry.last.as_ref().and_then(|l| l.signal).map(signal_name));
        }
        Ok(m)
    }

    /// The answer for a waiting client, once there is one.
    pub fn waited(&self, w: &Waiter, now: f64) -> Option<Message> {
        let run = self.state.runs.get(&w.run)?;
        let enough = w.count.is_some_and(|c| run.done >= c);
        // What waits for a run that was killed would wait forever.
        let stuck = run.running().len() == 0 && self.state.blocker(run).is_some_and(|b| b.hold.is_some() && b.ended());
        let late = w.deadline.is_some_and(|d| now >= d);
        if !(run.ended() || enough || stuck || late) {
            return None;
        }
        let mut m = self.results(w.run, now);
        if late && !run.ended() && !enough {
            m.fields.insert(0, ("time_limit_reached".into(), "1".into()));
        } else if !run.ended() && enough {
            m.fields.insert(0, ("count_reached".into(), "1".into()));
        }
        Some(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::testing::Folder;
    use crate::job::Record;
    use batchli_core::arguments::Limits;
    use batchli_core::event::{push_limits, push_template};
    use batchli_core::items::Template;
    use std::cell::RefCell;
    use std::rc::Rc;

    const G: u64 = 1 << 30;

    /// A computer that does what the test says.
    #[derive(Default)]
    struct World {
        started: Vec<Launch>,
        ended: HashMap<String, End>,
        memory: HashMap<String, u64>,
        stopped: Vec<String>,
        killed: Vec<String>,
        forgotten: Vec<String>,
        refuse: bool,
        /// systemd does not answer.
        silent: bool,
        /// Jobs cannot be ended.
        deaf: bool,
        watched: Vec<(Key, String, bool)>,
        shots: Vec<Shot>,
        /// Nobody watches the memory.
        blind: bool,
        limits: Vec<Limit>,
        /// Limits cannot be changed.
        rigid: bool,
    }
    #[derive(Clone, Default)]
    struct Fake(Rc<RefCell<World>>);

    impl Launcher for Fake {
        fn start(&mut self, launches: &[Launch]) -> Vec<Result<(), String>> {
            let mut w = self.0.borrow_mut();
            if w.refuse {
                return launches.iter().map(|_| Err("no room".into())).collect();
            }
            w.started.extend_from_slice(launches);
            launches.iter().map(|_| Ok(())).collect()
        }
        fn observe(&mut self, unit: &str, _: &Path) -> Observation {
            let w = self.0.borrow();
            if w.silent {
                return Observation::Unknown("no answer".into());
            }
            match w.ended.get(unit) {
                Some(end) => Observation::Ended(end.clone()),
                None if w.started.iter().any(|l| l.unit == unit) => {
                    let memory = w.memory.get(unit).copied().unwrap_or(0);
                    Observation::Running { memory, held: memory, cpu: 1.0 }
                }
                None => Observation::Ended(End::default()),
            }
        }
        fn limit(&mut self, limits: &[Limit]) -> Vec<Result<(), String>> {
            let mut w = self.0.borrow_mut();
            if w.rigid {
                return limits.iter().map(|_| Err("it is rigid".into())).collect();
            }
            w.limits.extend_from_slice(limits);
            limits.iter().map(|_| Ok(())).collect()
        }
        fn stop(&mut self, unit: &str) -> Result<(), String> {
            self.0.borrow_mut().stopped.push(unit.into());
            Ok(())
        }
        fn kill(&mut self, unit: &str) -> Result<(), String> {
            let mut w = self.0.borrow_mut();
            if w.deaf {
                return Err("it does not hear".into());
            }
            w.killed.push(unit.into());
            Ok(())
        }
        fn watch(&mut self, jobs: &[(Key, String, bool)]) -> bool {
            let mut w = self.0.borrow_mut();
            w.watched = jobs.to_vec();
            !w.blind
        }
        fn shots(&mut self) -> Vec<Shot> {
            std::mem::take(&mut self.0.borrow_mut().shots)
        }
        fn forget(&mut self, units: &[String]) {
            self.0.borrow_mut().forgotten.extend_from_slice(units);
        }
    }

    struct Bench {
        folder: Folder,
        fake: Fake,
        service: Service<Fake>,
        now: f64,
    }

    fn config() -> Config {
        Config { first_memory: G, ..Config::for_computer(100 * G, 10, 1) }
    }
    const ROOM: Room = Room { memory_available: 100 << 30, disk_free: 1 << 40 };

    impl Bench {
        fn new() -> Self {
            let (folder, fake) = (Folder::new(), Fake::default());
            let service = Service::open(&folder.0.join("s"), config(), fake.clone(), "boot1", None).unwrap();
            Bench { folder, fake, service, now: 1000.0 }
        }
        fn restart(&mut self, boot: &str) {
            self.service = Service::open(&self.folder.0.join("s"), config(), self.fake.clone(), boot, None).unwrap();
        }
        fn tick(&mut self) {
            self.now += 1.0;
            self.service.tick(ROOM, self.now).unwrap();
        }
        fn ask(&mut self, m: Message) -> Message {
            match self.service.handle(&m, self.now) {
                Answer::Now(m) => m,
                Answer::Later(w) => panic!("{w:?}"),
            }
        }
        fn verb(&mut self, verb: &str, name: &str, by: &str) -> Message {
            self.ask(request(verb, by).with("name", name))
        }
        /// The units that were started and have not ended, oldest first.
        fn running(&self) -> Vec<Launch> {
            let w = self.fake.0.borrow();
            w.started.iter().filter(|l| !w.ended.contains_key(&l.unit)).cloned().collect()
        }
        fn end(&self, launch: &Launch, end: End) {
            self.fake.0.borrow_mut().ended.insert(launch.unit.clone(), end);
        }
        fn exit(&self, launch: &Launch, code: i32) {
            let record = Record { exit: Some(code), cpu: 2.0, peak: 1000, ..Record::default() };
            self.end(launch, End { record: Some(record), ..End::default() });
        }
        fn finish_all(&mut self) {
            for _ in 0..1000 {
                self.tick();
                let running = self.running();
                if running.is_empty() {
                    return;
                }
                running.iter().for_each(|l| self.exit(l, 0));
            }
            panic!("the work does not end");
        }
    }

    impl Bench {
        fn log(&self) -> String {
            fs::read_to_string(self.folder.0.join("s/log")).unwrap()
        }
        /// The log in the folder of a run.
        fn run_log(&self, run: u64) -> String {
            fs::read_to_string(run_folder(&self.folder.0.join("s"), &self.service.state.runs[&run]).join("log")).unwrap()
        }
        fn journal(&self) -> String {
            fs::read_to_string(self.folder.0.join("s/journal")).unwrap()
        }
        fn killed(&self) -> usize {
            self.fake.0.borrow().killed.len()
        }
        fn tick_with(&mut self, room: Room) -> Result<(), String> {
            self.now += 10.0;
            self.service.tick(room, self.now)
        }
        /// As on a full disk whose reserve is used up: every write to the journal fails.
        fn break_journal(&mut self) {
            self.service.journal.fail(true);
        }
    }
    const NO_DISK: Room = Room { disk_free: 0, ..ROOM };
    const NO_MEMORY: Room = Room { memory_available: 0, ..ROOM };

    #[test]
    fn a_log_without_end_is_ended() {
        let mut b = Bench::new();
        b.service.config.log_limit = 1000;
        b.ask(run("x", &["a", "b"]));
        b.tick();
        let jobs = b.running();
        fs::write(jobs[0].folder.join("stdout"), vec![b'x'; 600]).unwrap();
        fs::write(jobs[0].folder.join("stderr"), vec![b'x'; 600]).unwrap();
        fs::write(jobs[1].folder.join("stderr"), vec![b'x'; 900]).unwrap();
        b.tick();
        b.tick();
        assert_eq!(b.fake.0.borrow().killed, [jobs[0].unit.clone()], "once, and only the one");
        b.end(&jobs[0], End::default());
        b.exit(&jobs[1], 0);
        b.tick();
        b.tick();
        let m = b.verb("results", "x", "agent:1");
        has(&m, "failed_log_limit", "1");
        has(&m, "done", "1");
        assert!(b.log().contains("critical\tend_for_log_size\trun=1\tname=x"));
        assert!(b.log().contains("size=1200\tlimit=1000"));
    }

    #[test]
    fn a_full_disk_ends_the_largest_writer() {
        let mut b = Bench::new();
        b.service.config.danger_disk = 100_000;
        b.ask(run("x", &["a", "b", "c"]));
        b.tick();
        let jobs = b.running();
        fs::write(jobs[0].folder.join("stdout"), vec![1; 10_000]).unwrap();
        fs::create_dir(jobs[1].folder.join("output.partial/deep")).unwrap();
        fs::write(jobs[1].folder.join("output.partial/deep/f"), vec![1; 90_000]).unwrap();
        b.tick_with(NO_DISK).unwrap();
        b.tick_with(NO_DISK).unwrap();
        assert_eq!(b.fake.0.borrow().killed, [jobs[1].unit.clone()], "the next one only after this one has gone");
        b.end(&jobs[1], End::default());
        b.tick_with(NO_DISK).unwrap();
        assert!(!jobs[1].folder.join("output.partial").exists(), "its space is free again");
        assert_eq!(b.fake.0.borrow().killed.len(), 2, "still full, so the second largest");
        b.end(&jobs[0], End::default());
        b.exit(&jobs[2], 0);
        b.tick();
        has(&b.verb("results", "x", "agent:1"), "failed_disk", "2");
        assert!(b.log().contains("end_to_free_disk") && b.log().contains("disk_free=0\tlimit=100000"));
    }

    #[test]
    fn jobs_are_not_ended_when_others_fill_the_disk() {
        let mut b = Bench::new();
        b.ask(run("x", &["a"]));
        b.tick();
        for _ in 0..20 {
            b.tick_with(NO_DISK).unwrap();
        }
        assert_eq!(b.killed(), 0);
        assert_eq!(b.log().matches("no job of Batchli is the reason").count(), 1);
    }

    #[test]
    fn memory_is_freed_although_nothing_can_be_written() {
        let mut b = Bench::new();
        b.ask(run("x", &["a", "b", "c"]));
        b.tick();
        b.break_journal();
        // One job has ended, which cannot be recorded.
        b.exit(&b.running()[0], 0);
        assert!(b.tick_with(NO_MEMORY).is_err());
        assert_eq!(b.killed(), 1);
        let first = b.fake.0.borrow().killed[0].clone();
        b.fake.0.borrow_mut().ended.insert(first.clone(), End::default());
        assert!(b.tick_with(NO_MEMORY).is_err());
        assert_eq!(b.killed(), 2);
        assert_ne!(b.fake.0.borrow().killed[1], first, "not the one that has already gone");
        // Once there is space again, everything is recorded and continues.
        b.service.journal.fail(false);
        b.end(&b.running()[0], End::default());
        b.now += 1000.0;
        b.finish_all();
        let m = b.verb("results", "x", "agent:1");
        has(&m, "done", "3");
        has(&m, "state", "done");
        b.restart("boot1");
        has(&b.verb("results", "x", "agent:1"), "done", "3");
    }

    #[test]
    fn kill_works_although_nothing_can_be_written() {
        for verb in ["kill", "stop"] {
            let mut b = Bench::new();
            b.ask(run("x", &["a", "b", "c"]));
            b.tick();
            b.break_journal();
            has(&b.verb(verb, "x", "agent:1"), "error", "not_recorded");
            let told = if verb == "kill" { b.killed() } else { b.fake.0.borrow().stopped.len() };
            assert_eq!(told, 3);
            b.running().iter().for_each(|l| b.end(l, End::default()));
            assert!(b.tick_with(ROOM).is_err());
            assert!(b.tick_with(ROOM).is_err());
            b.service.journal.fail(false);
            b.tick();
            b.tick();
            assert_eq!(b.fake.0.borrow().started.len(), 3, "nothing started again");
            has(&b.verb("results", "x", "agent:1"), "state", if verb == "kill" { "killed with batchli kill by agent:1" } else { "stopped" });
        }
    }

    #[test]
    fn the_end_of_a_job_keeps_its_time_until_it_can_be_written() {
        let mut b = Bench::new();
        b.ask(run("x", &["a"]));
        b.tick();
        b.break_journal();
        b.exit(&b.running()[0], 0);
        assert!(b.tick_with(ROOM).is_err());
        let ended = b.now;
        for _ in 0..10 {
            assert!(b.tick_with(ROOM).is_err());
        }
        b.service.journal.fail(false);
        b.tick();
        assert_eq!(b.service.state.runs[&1].entries[0].last.as_ref().unwrap().time, ended);
    }

    #[test]
    fn values_of_env_are_in_no_lasting_file() {
        let mut b = Bench::new();
        let with = |m: Message| m.with("secret", "TOKEN=hush-hush").with("env", "LANG=C");
        b.ask(with(run("x", &["a", "b"])));
        b.tick();
        let l = b.running();
        let order = Order::decode(&fs::read_to_string(l[0].folder.join("order")).unwrap()).unwrap();
        let file = order.secrets.unwrap();
        assert_eq!(secrets::read(&file).unwrap(), [("TOKEN".to_string(), "hush-hush".to_string())]);
        assert!(b.journal().contains("secret=TOKEN"));
        // A restart of the service in between changes nothing.
        b.restart("boot1");
        b.exit(&l[0], 0);
        b.tick();
        assert!(file.exists(), "one item still needs it");
        b.exit(&l[1], 1);
        b.tick();
        assert!(!file.exists());
        fn search(folder: &Path) -> bool {
            fs::read_dir(folder).unwrap().flatten().any(|e| {
                if e.path().is_dir() { search(&e.path()) } else { String::from_utf8_lossy(&fs::read(e.path()).unwrap()).contains("hush") }
            })
        }
        assert!(!search(&b.folder.0));
        // To repeat it, the value is needed again.
        for (verb, command) in [("retry", "batchli retry x --failed --env TOKEN"), ("rerun", "batchli rerun x --env TOKEN")] {
            let m = b.verb(verb, "x", "agent:1");
            has(&m, "error", "needs_env");
            assert!(m.get("hint").unwrap().ends_with(command));
        }
        let m = b.ask(request("retry", "agent:1").with("name", "x").with("secret", "TOKEN=new"));
        assert_eq!(m.get("error"), None);
        assert_eq!(secrets::read(&file).unwrap()[0].1, "new");
        b.finish_all();
        has(&b.verb("results", "x", "agent:1"), "state", "done");
        assert!(!file.exists() && !b.log().contains("hush"));
    }

    #[test]
    fn a_stopped_run_keeps_its_values_and_a_killed_one_does_not() {
        for (verb, kept) in [("stop", true), ("kill", false)] {
            let mut b = Bench::new();
            b.ask(run("x", &["a"]).with("secret", "TOKEN=t"));
            b.tick();
            b.verb(verb, "x", "human");
            b.running().iter().for_each(|l| b.end(l, End::default()));
            b.tick();
            assert_eq!(secrets::path(&b.folder.0.join("s"), 1).exists(), kept, "{verb}");
            let m = b.verb("resume", "x", "human");
            assert_eq!(m.get("error"), if kept { None } else { Some("needs_env") });
        }
    }

    #[test]
    fn the_log_tells_who_changed_what() {
        let mut b = Bench::new();
        b.ask(run("x", &["a"]));
        b.ask(run("x", &["b"]));
        b.verb("stop", "x", "agent:2");
        b.ask(request("stop", "agent:2").with("name", "x").with("force", 1).with("reason", "in the way"));
        b.verb("results", "x", "agent:3");
        let log = b.log();
        for part in ["verb=run\tby=agent:1\tproject=/p\tname=x", "by=agent:2\tproject=/p\tname=x\trun=1\tresult=not_yours", "reason=in the way\toverruled_owner=1\tresult=ok"] {
            assert!(log.contains(part), "{part} in {log}");
        }
        assert!(!log.contains("agent:3"), "reading changes nothing");
        assert!(!log.contains("force") && !b.run_log(1).contains("force"));
        assert!(b.journal().contains("extended\trun=1\tby=agent:1"));
    }

    #[test]
    fn failures_are_grouped_by_their_last_line() {
        let mut b = Bench::new();
        let items: Vec<String> = (0..8).map(|i| format!("i{i}")).collect();
        b.ask(run("x", &items.iter().map(String::as_str).collect::<Vec<_>>()));
        b.tick();
        for l in b.running() {
            let n: u32 = l.folder.parent().unwrap().file_name().unwrap().to_str().unwrap()[1..].parse().unwrap();
            let last = if n < 6 { format!("speed {n}00 is not physical") } else { "KeyError: 'a'\n@batchli score=1".into() };
            fs::write(l.folder.join("stderr"), format!("ERROR: harmless\n{last}\n\n")).unwrap();
            b.exit(&l, 1);
        }
        b.tick();
        let m = b.verb("logs", "x", "agent:1");
        let got: Vec<&str> = m.all("failure").collect();
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(got[0].starts_with("items=6 cause=error exit=1 last_line=speed ") && got[0].ends_with(" ...]"), "{got:?}");
        assert_eq!(got[1], "items=2 cause=error exit=1 last_line=KeyError: 'a' [i6 i7]");
        assert_eq!(last_line("a\n1%\r2%\n\n"), "2%");
        assert_eq!(last_line(""), "");
    }

    #[test]
    fn what_waits_in_vain_says_so() {
        let mut b = Bench::new();
        b.ask(run("first", &["a"]));
        b.ask(run("second", &[]).with("after", "first"));
        b.tick();
        assert!(b.verb("logs", "second", "agent:1").get("next").unwrap().contains("wait"));
        b.verb("kill", "first", "agent:1");
        b.running().iter().for_each(|l| b.end(l, End::default()));
        b.tick();
        for verb in ["results", "logs"] {
            let m = b.verb(verb, "second", "agent:1");
            assert!(m.get("next").unwrap().ends_with("first was killed with batchli kill by agent:1. See: batchli logs first"), "{m:?}");
        }
        assert!(b.verb("logs", "second", "agent:1").all("history").any(|h| h.contains("verb=run")));
    }

    #[test]
    fn an_agent_finds_out_why_with_grep_alone() {
        let mut b = Bench::new();
        b.ask(run("sweep", &["seed=1", "seed=2"]));
        b.tick();
        for l in b.running() {
            let bad = l.folder.to_str().unwrap().contains("seed=2");
            fs::write(l.folder.join("stderr"), if bad { "Traceback: bad shape\n" } else { "fine\n" }).unwrap();
            b.exit(&l, i32::from(bad));
        }
        b.tick();
        let grep = |pattern: &str| {
            let out = std::process::Command::new("grep").args(["-rn", pattern, "projects"]).current_dir(b.folder.0.join("s")).output();
            String::from_utf8(out.unwrap().stdout).unwrap()
        };
        // The output says by its path where it comes from.
        let found = grep("Traceback");
        assert!(found.starts_with("projects/p-") && found.contains("/sweep/g1/seed=2/a1/stderr:1:"), "{found}");
        // A line about an end says by itself which item it was, and why.
        let found = grep("cause=error");
        assert!(found.contains("/sweep/g1/log:") && found.contains("name=sweep\titem=seed=2\tattempt=1"), "{found}");
        assert_eq!(found.lines().filter(|l| l.contains("/log:")).count(), 1);
    }

    #[test]
    fn an_agent_finds_out_why_with_logs_alone() {
        let mut b = Bench::new();
        b.ask(run("x", &["a", "b"]));
        b.ask(run("other", &["a"]));
        b.tick();
        b.tick_with(NO_MEMORY).unwrap();
        let unit = b.fake.0.borrow().killed[0].clone();
        let job = b.running().into_iter().find(|l| l.unit == unit).unwrap();
        b.end(&job, End::default());
        b.now += 1000.0;
        b.tick();
        b.ask(request("stop", "human").with("name", "x").with("force", 1).with("reason", "wrong data"));
        let (name, item) = if unit.contains("-r2-") { ("other", "a") } else { ("x", if unit.contains("-i0-") { "a" } else { "b" }) };
        let m = b.ask(request("logs", "agent:1").with("name", name).with("item", item));
        let history: Vec<&str> = m.all("history").collect();
        assert!(history.iter().any(|h| h.contains("end_to_free_memory") && h.contains("memory_available=0")), "{history:?}");
        assert!(m.get("earlier_attempt").unwrap().ends_with("/a1"));
        let m = b.verb("logs", "x", "agent:1");
        let history: Vec<&str> = m.all("history").collect();
        assert!(!m.encode().contains("force"));
        assert!(history.last().unwrap().contains("verb=stop by=human reason=wrong data overruled_owner=1 result=ok"), "{history:?}");
        assert!(history.iter().all(|h| !h.contains("Z start ")) && history.len() <= HISTORY);
    }

    #[test]
    fn the_log_tells_why_a_job_had_to_go() {
        let mut b = Bench::new();
        b.ask(run("x", &["a", "b"]));
        b.tick();
        b.tick_with(NO_MEMORY).unwrap();
        let log = b.log();
        let line = log.lines().find(|l| l.contains("end_to_free_memory")).unwrap();
        for part in ["critical", "name=x", "attempt=1", "memory_available=0", "limit=", "used=", "candidates=2", "rule="] {
            assert!(line.contains(part), "{part} in {line}");
        }
        assert!(!log.contains("\tstart\t"), "routine is only in the log of the run");
        assert!(b.run_log(1).contains(line) && b.run_log(1).contains("info\tstart\trun=1"));
        b.finish_all();
        assert!(b.run_log(1).contains("\tend\trun=1") && b.run_log(1).contains("cause=ok\texit=0"));
    }

    #[test]
    fn silence_and_deafness_are_told_once() {
        let mut b = Bench::new();
        b.ask(run("x", &["a"]));
        b.tick();
        b.fake.0.borrow_mut().silent = true;
        (0..50).for_each(|_| b.tick());
        assert_eq!(b.log().matches("no answer").count(), 1);
        assert_eq!(b.running().len(), 1, "it is not taken for ended");
        b.fake.0.borrow_mut().silent = false;
        b.fake.0.borrow_mut().deaf = true;
        b.verb("kill", "x", "agent:1");
        (0..50).for_each(|_| b.tick());
        assert_eq!(b.log().matches("cannot_end").count(), 1);
        b.fake.0.borrow_mut().deaf = false;
        b.tick();
        assert_eq!(b.killed(), 1);
    }

    #[test]
    fn a_failed_kill_for_memory_is_tried_again() {
        let mut b = Bench::new();
        b.ask(run("x", &["a"]));
        b.tick();
        b.fake.0.borrow_mut().deaf = true;
        b.tick_with(NO_MEMORY).unwrap();
        b.fake.0.borrow_mut().deaf = false;
        b.tick_with(NO_MEMORY).unwrap();
        assert_eq!(b.killed(), 1);
    }

    fn request(verb: &str, by: &str) -> Message {
        Message::new(verb).with("project", "/p").with("submitter", by).with("directory", "/")
    }
    fn run_with(name: &str, by: &str, items: &[&str], limits: Limits) -> Message {
        let mut m = request("run", by).with("name", name).with("env", "PATH=/usr/bin:/bin");
        let words = if items.is_empty() { vec!["sh"] } else { vec!["sh", "{}"] };
        push_template(&mut m, &Template::Arguments(words.into_iter().map(String::from).collect()));
        push_limits(&mut m, &limits);
        items.iter().for_each(|i| m.push("item", i));
        m
    }
    fn run(name: &str, items: &[&str]) -> Message {
        run_with(name, "agent:1", items, Limits { cpus: 1, ..Limits::default() })
    }
    fn has(m: &Message, key: &str, value: &str) {
        assert_eq!(m.get(key), Some(value), "{key} in {m:?}");
    }

    #[test]
    fn a_run_from_submission_to_results() {
        let mut b = Bench::new();
        let m = b.ask(run("x", &["a", "b", "c"]));
        assert_eq!(m.verb, "submitted");
        has(&m, "total", "3");
        has(&m, "memory_cap", &G.to_string());
        b.tick();
        assert_eq!(b.running().len(), 3);
        for l in b.running() {
            fs::write(l.folder.join("stderr"), "noise\n@batchli score=2\n").unwrap();
            fs::write(l.folder.join("output.partial/picture"), "p").unwrap();
            b.exit(&l, 0);
        }
        b.tick();
        let m = b.verb("results", "x", "agent:1");
        has(&m, "state", "done");
        has(&m, "score_mean", "2");
        assert_eq!(m.fields.last().unwrap().0, "next");
        assert_eq!(fs::read_to_string(m.get("rows").unwrap()).unwrap().lines().count(), 4);
        let log = b.ask(request("logs", "agent:1").with("name", "x").with("item", "b"));
        assert!(Path::new(log.get("output").unwrap()).join("picture").exists());
        assert!(!log.get("output").unwrap().contains("partial"));
        assert_eq!(b.fake.0.borrow().forgotten.len(), 3);
    }

    #[test]
    fn the_order_for_a_job() {
        let mut b = Bench::new();
        b.ask(run("x", &["a b"]).with("env", "KEEP=1"));
        b.tick();
        let l = b.running().remove(0);
        let order = Order::decode(&fs::read_to_string(l.folder.join("order")).unwrap()).unwrap();
        assert_eq!(order.command, ["sh", "a b"]);
        let get = |k: &str| order.environment.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).unwrap_or_default();
        assert_eq!((get("KEEP"), get("BATCHLI_JOB"), get("OMP_NUM_THREADS")), ("1".into(), "x/a b".into(), "1".into()));
        for folder in ["BATCHLI_OUTPUT_DIR", "BATCHLI_STATE", "TMPDIR"] {
            assert!(Path::new(&get(folder)).is_dir(), "{folder}");
        }
        assert!(!get("BATCHLI_SEED").is_empty());
        assert_eq!(l.cap, G);
        b.exit(&l, 0);
        b.tick();
        assert!(!Path::new(&get("TMPDIR")).exists(), "scratch files are removed");
        assert!(!Path::new(&get("BATCHLI_STATE")).exists(), "checkpoints too, now that the item is finished");
    }

    #[test]
    fn a_failure_keeps_its_output_apart() {
        let mut b = Bench::new();
        b.ask(run("x", &["a"]));
        b.tick();
        b.exit(&b.running()[0], 1);
        b.tick();
        let m = b.verb("results", "x", "agent:1");
        has(&m, "state", "failed");
        has(&m, "failed_error", "1");
        let log = b.ask(request("logs", "agent:1").with("name", "x").with("item", "a"));
        assert!(log.get("output").unwrap().ends_with("output.partial"));
        has(&log, "cause", "error");
        b.verb("retry", "x", "agent:1");
        b.finish_all();
        has(&b.verb("results", "x", "agent:1"), "state", "done");
    }

    #[test]
    fn the_end_tells_the_signal_or_who_used_batchli_kill() {
        let mut b = Bench::new();
        b.ask(run("crash", &["a"]));
        b.tick();
        let record = Record { signal: Some(11), ..Record::default() };
        b.end(&b.running()[0], End { record: Some(record), ..End::default() });
        b.tick();
        let ask = |b: &mut Bench, name: &str| b.ask(request("logs", "agent:1").with("name", name).with("item", "a"));
        let m = ask(&mut b, "crash");
        assert_eq!((m.get("cause"), m.get("signal"), m.get("exit")), (Some("error"), Some("SIGSEGV"), None));
        let all = b.verb("logs", "crash", "agent:1");
        assert!(all.get("failure").unwrap().contains("signal=SIGSEGV"), "{all:?}");
        assert!(b.run_log(1).contains("signal=SIGSEGV"));

        b.ask(run("sweep", &["a"]));
        b.tick();
        b.verb("kill", "sweep", "agent:2");
        b.verb("kill", "sweep", "agent:1");
        b.end(&b.running()[0], End::default());
        b.tick();
        has(&b.verb("results", "sweep", "agent:1"), "state", "killed with batchli kill by agent:1");
        let m = ask(&mut b, "sweep");
        assert_eq!((m.get("cause"), m.get("signal")), (Some("on_request"), Some("SIGKILL")));
    }

    #[test]
    fn a_memory_kill_is_repeated_with_twice_the_cap() {
        let mut b = Bench::new();
        b.ask(run("x", &["a"]));
        b.tick();
        b.end(&b.running()[0], End { memory_kill: true, ..End::default() });
        b.tick();
        assert_eq!(b.running()[0].cap, 2 * G);
        assert!(b.running()[0].unit.ends_with("-a2.service"));
    }

    impl Bench {
        fn uses(&self, l: &Launch, memory: u64) {
            self.fake.0.borrow_mut().memory.insert(l.unit.clone(), memory);
        }
        /// The limits that were set since the last call: cap and brake in GiB.
        fn limits(&self) -> Vec<(u64, Option<f64>)> {
            let gib = |b: u64| b as f64 / G as f64;
            std::mem::take(&mut self.fake.0.borrow_mut().limits).iter().map(|l| (l.cap / G, l.brake.map(gib))).collect()
        }
        /// One job with a cap of 10 GiB that has reached its brake.
        fn at_the_brake() -> (Bench, Launch) {
            let mut b = Bench::new();
            b.service.config.first_memory = 10 * G;
            b.ask(run("x", &["a"]));
            b.tick();
            let l = b.running().remove(0);
            assert_eq!((l.cap, l.brake), (10 * G, Some(9 * G)));
            b.uses(&l, 8 * G);
            b.tick();
            assert_eq!(b.limits(), []);
            b.uses(&l, 9 * G);
            (b, l)
        }
    }

    #[test]
    fn a_job_at_its_brake_gets_a_larger_cap() {
        let (mut b, l) = Bench::at_the_brake();
        b.tick();
        assert_eq!(b.limits(), [(20, Some(18.0))]);
        b.tick();
        assert_eq!(b.limits(), [], "once");
        assert!(b.run_log(1).contains("raise_cap"), "{}", b.run_log(1));
        b.uses(&l, 18 * G);
        b.tick();
        assert_eq!(b.limits(), [(40, Some(38.0))], "again");
        // A service that was restarted knows the cap, and sets it once more: it may not have come so far.
        b.restart("boot1");
        b.tick();
        assert_eq!(b.limits(), [(40, Some(38.0))]);
        let record = Record { exit: Some(0), peak: 30 * G, ..Record::default() };
        b.end(&l, End { record: Some(record), ..End::default() });
        b.tick();
        assert!(b.journal().contains(&format!("peak={}", 30 * G)));
        assert_eq!(b.killed(), 0);
    }

    #[test]
    fn without_memory_the_brake_is_taken_off() {
        let (mut b, l) = Bench::at_the_brake();
        let short = Room { memory_available: 11 * G, ..ROOM };
        (0..3).for_each(|_| b.tick_with(short).unwrap());
        assert_eq!(b.limits(), [(10, None)], "once");
        assert_eq!(b.log().matches("cannot_raise_cap").count(), 1);
        b.tick();
        assert_eq!(b.limits(), [(20, Some(18.0))], "there is memory now, and it still runs");
        b.uses(&l, 18 * G);
        (0..2).for_each(|_| b.tick_with(short).unwrap());
        assert_eq!(b.limits(), [(20, None)]);
        b.end(&l, End { memory_kill: true, ..End::default() });
        b.tick();
        assert!(b.journal().contains("cause=memory_cap"));
        assert_eq!(b.running()[0].cap, 40 * G);
    }

    #[test]
    fn a_full_journal_does_not_leave_the_brake_on() {
        let (mut b, _) = Bench::at_the_brake();
        b.break_journal();
        let _ = b.tick_with(ROOM);
        assert_eq!(b.limits(), [(10, None)]);
        b.service.journal.fail(false);
        b.tick();
        assert_eq!(b.limits(), [(20, Some(18.0))]);
    }

    #[test]
    fn limits_that_could_not_be_set_are_set_later() {
        let (mut b, _) = Bench::at_the_brake();
        b.fake.0.borrow_mut().rigid = true;
        b.tick();
        assert!(!b.log().contains("it is rigid"), "it may just have ended");
        b.tick();
        assert!(b.log().contains("it is rigid"));
        b.fake.0.borrow_mut().rigid = false;
        b.tick();
        b.tick();
        assert_eq!((b.limits(), b.journal().matches("\traised\t").count()), (vec![(20, Some(18.0))], 1));
    }

    #[test]
    fn a_job_in_lent_memory_is_watched_and_runs_again() {
        let (mut b, l) = Bench::at_the_brake();
        b.service.config.pool_memory = 10 * G;
        b.service.config.other_job_memory = 70 * G;
        b.service.config.shares.clear();
        b.tick();
        assert_eq!(b.limits(), [(10, None)], "its project may not use more than the pool");
        b.service.config.pool_memory = 70 * G;
        b.service.config.reserve_memory = 95 * G;
        b.tick();
        assert_eq!(b.fake.0.borrow().watched, [((1, 0), l.unit.clone(), false)]);
        assert!(b.journal().contains(&format!("lent={}", 10 * G)), "{}", b.journal());
        // The kernel ended it far below its cap: that says nothing about its need.
        b.end(&l, End { memory_kill: true, ..End::default() });
        b.service.config.reserve_memory = 10 * G;
        b.tick();
        assert!(b.journal().contains("cause=needs_room"));
        assert_eq!((b.running()[0].cap, b.running()[0].tentative), (20 * G, false));
    }

    #[test]
    fn raised_caps_can_be_turned_off() {
        let mut b = Bench::new();
        b.service.config.raise_caps = false;
        b.ask(run("x", &["a"]));
        b.tick();
        assert_eq!(b.running()[0].brake, None);
        b.uses(&b.running()[0], G);
        b.tick();
        assert_eq!(b.limits(), []);
    }

    #[test]
    fn a_single_command_is_not_repeated_after_a_memory_kill() {
        let mut b = Bench::new();
        b.ask(run("x", &[]));
        b.tick();
        b.end(&b.running()[0], End { memory_kill: true, ..End::default() });
        b.tick();
        assert!(b.running().is_empty());
        let look = b.ask(Message::new("look").with("run", 1));
        has(&look, "cause", "memory_cap");
        has(&look, "ended", "1");
    }

    #[test]
    fn a_restart_of_the_service_loses_nothing_and_adopts_running_jobs() {
        let mut b = Bench::new();
        b.ask(run("x", &["a", "b"]));
        b.tick();
        let before = b.running();
        b.restart("boot1");
        b.tick();
        assert_eq!(b.fake.0.borrow().started.len(), 2, "nothing started twice");
        before.iter().for_each(|l| b.exit(l, 0));
        b.tick();
        has(&b.verb("results", "x", "agent:1"), "done", "2");
    }

    #[test]
    fn a_crash_between_the_journal_and_the_start() {
        let mut b = Bench::new();
        b.ask(run("x", &["a"]));
        b.ask(run("single", &[]));
        b.tick();
        // As if the units had never been created.
        b.fake.0.borrow_mut().started.clear();
        b.restart("boot1");
        b.tick();
        let units: Vec<String> = b.running().iter().map(|l| l.unit.clone()).collect();
        assert_eq!(units.len(), 1, "the item runs again, the single command does not");
        assert!(units[0].ends_with("-a2.service"));
        has(&b.verb("results", "single", "agent:1"), "failed_lost", "1");
    }

    #[test]
    fn after_a_reboot_items_are_repeated_once_and_finished_ones_are_kept() {
        let mut b = Bench::new();
        b.ask(run("x", &["a", "b"]));
        b.tick();
        let done = b.running().remove(0);
        fs::write(done.folder.join("exit"), Record { exit: Some(0), ..Record::default() }.encode()).unwrap();
        b.restart("boot2");
        b.tick();
        let m = b.verb("results", "x", "agent:1");
        has(&m, "done", "1");
        has(&m, "running", "1");
        b.restart("boot3");
        b.tick();
        has(&b.verb("results", "x", "agent:1"), "failed_suspect", "1");
    }

    #[test]
    fn stopping_and_resuming() {
        let mut b = Bench::new();
        b.ask(run("x", &["a", "b"]));
        b.tick();
        let m = b.ask(request("stop", "agent:1").with("name", "x").with("reason", "worse"));
        has(&m, "state", "stopping");
        assert_eq!(b.fake.0.borrow().stopped.len(), 2);
        has(&b.verb("resume", "x", "agent:1"), "error", "stopping");
        let running = b.running();
        b.exit(&running[0], 143);
        b.exit(&running[1], 0);
        b.tick();
        let m = b.verb("results", "x", "agent:1");
        for (k, v) in [("state", "stopped"), ("done", "1"), ("waiting", "1"), ("failed", "0"), ("reason", "worse")] {
            has(&m, k, v);
        }
        b.verb("resume", "x", "agent:1");
        b.finish_all();
        has(&b.verb("results", "x", "agent:1"), "done", "2");
    }

    #[test]
    fn a_stop_is_carried_out_after_a_restart() {
        let mut b = Bench::new();
        b.ask(run("x", &["a"]));
        b.tick();
        b.verb("stop", "x", "agent:1");
        b.fake.0.borrow_mut().stopped.clear();
        b.restart("boot1");
        b.tick();
        assert_eq!(b.fake.0.borrow().stopped.len(), 1);
        b.tick();
        assert_eq!(b.fake.0.borrow().stopped.len(), 1, "told once");
    }

    /// Two large jobs that fill the pool, and a tentative one.
    fn lent() -> (Bench, Vec<Launch>, Launch) {
        let mut b = Bench::new();
        // Both programs become known: 3 items each, of 1 and of 20 GiB.
        b.service.config.first_memory = 64 * G;
        for (name, program, size) in [("small", "true", G), ("large", "false", 20 * G)] {
            b.ask(run_with(name, "agent:1", &["1", "2", "3"], Limits { cpus: 1, ..Limits::default() }).with("arg", program));
            let mut left = 3;
            while left > 0 {
                b.tick();
                for l in b.running() {
                    let record = Record { exit: Some(0), peak: size, ..Record::default() };
                    b.end(&l, End { record: Some(record), ..End::default() });
                    left -= 1;
                }
            }
            b.tick();
        }
        // Two large jobs get 30 GiB each of the pool, and nothing else fits.
        b.service.config.pool_memory = 61 * G;
        b.ask(run_with("large2", "agent:1", &["4", "5"], Limits { cpus: 1, ..Limits::default() }).with("arg", "false"));
        b.tick();
        let guaranteed = b.running();
        b.ask(run_with("small2", "agent:1", &["7"], Limits { cpus: 1, ..Limits::default() }).with("arg", "true"));
        b.tick();
        let mut tentative: Vec<Launch> = b.running().into_iter().filter(|l| l.tentative).collect();
        assert_eq!((guaranteed.len(), tentative.len()), (2, 1), "{:?}", b.running());
        let tentative = tentative.remove(0);
        let unit = tentative.unit.clone();
        assert_eq!(b.fake.0.borrow().watched, [((4, 0), unit, false)], "watched before it starts");
        (b, guaranteed, tentative)
    }

    #[test]
    fn what_the_guard_ends_runs_again() {
        let (mut b, _, tentative) = lent();
        // It ends in the middle of a round, and systemd knows nothing about the reason.
        b.fake.0.borrow_mut().shots.push(Shot { key: (4, 0), used: G, memory_available: 9 * G, stalled: false });
        b.end(&tentative, End::default());
        b.tick();
        assert!(b.journal().contains("cause=needs_room"), "{}", b.journal());
        assert_eq!(b.log().matches("end_tentative").count(), 1);
        assert_eq!((b.killed(), b.running().len()), (0, 2), "it waits for a place of its own");
        b.finish_all();
        assert!(b.fake.0.borrow().started.iter().filter(|l| l.tentative).count() == 1);
        // Late news about a job that has ended changes nothing.
        b.fake.0.borrow_mut().shots.push(Shot { key: (4, 0), used: G, memory_available: 9 * G, stalled: true });
        b.tick();
        assert!(b.service.ending.is_empty() && b.log().contains("stall"));
    }

    #[test]
    fn without_a_guard_nothing_is_tentative() {
        let (mut b, _, _) = lent();
        b.fake.0.borrow_mut().blind = true;
        b.tick();
        assert!(!b.service.config.tentative && b.log().contains("nobody watches"));
        b.ask(run_with("small3", "agent:1", &["8"], Limits { cpus: 1, ..Limits::default() }).with("arg", "true"));
        b.tick();
        assert_eq!(b.running().len(), 3);
    }

    #[test]
    fn a_guard_that_fails_just_now_lets_nothing_start_unwatched() {
        let (mut b, _, tentative) = lent();
        b.end(&tentative, End { record: Some(Record { exit: Some(0), peak: G, ..Record::default() }), ..End::default() });
        b.tick();
        b.ask(run_with("small3", "agent:1", &["8"], Limits { cpus: 1, ..Limits::default() }).with("arg", "true"));
        // The round that would start it is the first one that finds nobody watching.
        b.fake.0.borrow_mut().blind = true;
        b.tick();
        assert_eq!(b.fake.0.borrow().watched.len(), 1, "it was chosen");
        assert_eq!(b.running().len(), 2, "but it did not start");
        b.finish_all();
        assert!(b.fake.0.borrow().started.last().is_some_and(|l| !l.tentative), "it runs once there is room in the pool");
    }

    #[test]
    fn a_tentative_job_goes_when_its_memory_is_needed_and_runs_again() {
        let (mut b, guaranteed, tentative) = lent();
        let use_memory = |b: &Bench, l: &Launch, size: u64| {
            b.fake.0.borrow_mut().memory.insert(l.unit.clone(), size);
        };
        use_memory(&b, &tentative, G);
        guaranteed.iter().for_each(|l| use_memory(&b, l, l.cap - G));
        (0..3).for_each(|_| b.tick());
        assert_eq!(b.killed(), 0, "the pool is full, but the computer has room");
        (0..3).for_each(|_| b.tick_with(Room { memory_available: 19 * G / 2, ..ROOM }).unwrap());
        assert_eq!(b.fake.0.borrow().killed, [tentative.unit.clone()], "once, and nothing else");
        b.end(&tentative, End { memory_kill: true, ..End::default() });
        b.tick();
        assert!(b.journal().contains("cause=needs_room") && b.log().contains("end_tentative"));
        guaranteed.iter().for_each(|l| b.exit(l, 0));
        b.tick();
        b.tick();
        let again = b.running();
        assert!(again.len() == 1 && !again[0].tentative && again[0].cap == tentative.cap, "{again:?}");
        b.finish_all();
    }

    #[test]
    fn only_a_human_promotes_and_only_what_waits() {
        let mut b = Bench::new();
        b.ask(run_with("x", "agent:1", &["a", "b"], Limits { cpus: 8, ..Limits::default() }));
        b.ask(request("run", "agent:1").with("name", "y").with("arg", "true").with("cpus", 1).with("gpus", 0).with("after", "x"));
        b.tick();
        has(&b.verb("promote", "x", "agent:1"), "error", "only_human");
        has(&b.verb("promote", "y", "human"), "error", "starts_after");
        assert_eq!(b.verb("promote", "x", "human").get("error"), None);
        assert!(b.service.state.runs[&1].promoted.is_some());
        b.restart("boot1");
        assert!(b.service.state.runs[&1].promoted.is_some(), "it is in the journal");
        b.ask(request("promote", "human").with("name", "x").with("on", 0));
        assert!(b.service.state.runs[&1].promoted.is_none());
        b.finish_all();
        has(&b.verb("promote", "x", "human"), "error", "not_waiting");
    }

    #[test]
    fn a_number_chooses_an_older_version() {
        let mut b = Bench::new();
        b.ask(run("x", &["a", "b"]));
        b.tick();
        b.verb("rerun", "x", "agent:1");
        b.tick();
        has(&b.ask(request("kill", "human").with("name", "x").with("run", 7)), "error", "bad_request");
        has(&b.ask(request("kill", "human").with("name", "y").with("run", 1)), "error", "bad_request");
        assert_eq!(b.killed(), 0);
        b.ask(request("kill", "human").with("name", "x").with("run", 1));
        assert!(b.service.state.runs[&1].killed() && b.service.state.runs[&2].hold.is_none());
    }

    #[test]
    fn statistics_are_gathered_and_can_be_summarized() {
        let mut b = Bench::new();
        b.service.started("1", b.now);
        b.ask(run("x", &["a", "b"]));
        b.verb("results", "nothing", "agent:1");
        b.ask(Message::new("mistake").with("submitter", "agent:1").with("problem", "batchli run has no option --foo"));
        (0..100).for_each(|_| b.tick());
        b.finish_all();
        let root = b.folder.0.join("s");
        let verbs: Vec<String> = crate::log::read(&root, "statistics").into_iter().map(|(_, m)| m.verb).collect();
        assert_eq!(verbs, ["settings", "mistake", "mistake", "computer", "job", "job"]);
        let lines = crate::log::read(&root, "statistics");
        has(&lines[3].1, "jobs", "2.00");
        let events = crate::journal::read(&root.join("journal")).unwrap();
        let text = crate::summary::summarize(&events, &lines, 0.0, b.now).unwrap();
        assert!(text.contains("attempts_ended=ok:2\n") && text.contains("no option --foo"), "{text}");
    }

    #[test]
    fn a_kill_is_for_good() {
        let mut b = Bench::new();
        b.ask(run("x", &["a"]));
        b.tick();
        b.verb("kill", "x", "agent:1");
        assert_eq!(b.fake.0.borrow().killed.len(), 1);
        b.end(&b.running()[0], End::default());
        b.tick();
        has(&b.verb("results", "x", "agent:1"), "state", "killed with batchli kill by agent:1");
        has(&b.verb("resume", "x", "agent:1"), "error", "killed");
        assert!(b.running().is_empty());
        // Submitting it again starts a new generation.
        has(&b.ask(run("x", &["a"])), "generation", "2");
    }

    #[test]
    fn what_a_human_ended_stays_ended_for_agents() {
        let mut b = Bench::new();
        b.ask(run("x", &["a"]));
        b.verb("kill", "x", "human");
        for m in [run("x", &["a"]), request("rerun", "agent:1").with("name", "x"), request("resume", "agent:1").with("name", "x").with("force", 1)] {
            let m = b.ask(m);
            has(&m, "error", "ended_by_human");
            assert!(!m.get("hint").unwrap().contains("force"));
        }
        has(&b.ask(run_with("x", "human", &["a"], Limits { cpus: 1, ..Limits::default() })), "generation", "2");
    }

    #[test]
    fn the_work_of_others_is_protected() {
        let mut b = Bench::new();
        b.ask(run("x", &["a"]));
        for verb in ["stop", "kill", "retry", "update", "rerun"] {
            let m = b.ask(request(verb, "agent:2").with("name", "x").with("program", "sh"));
            has(&m, "error", "not_yours");
            assert!(!m.get("hint").unwrap().contains("force"));
        }
        has(&b.ask(run_with("x", "agent:2", &["b"], Limits { cpus: 1, ..Limits::default() })), "error", "not_yours");
        has(&b.verb("results", "x", "agent:2"), "total", "1");
        has(&b.ask(request("stop", "agent:2").with("name", "x").with("force", 1)), "state", "stopped");
    }

    #[test]
    fn repeating_a_command_attaches_to_it() {
        let mut b = Bench::new();
        b.ask(run("x", &["a", "b"]));
        let m = b.ask(run("x", &["a", "b"]));
        has(&m, "attached", "1");
        has(&m, "run", "1");
        let m = b.ask(run("x", &["b", "c"]));
        has(&m, "added_items", "1");
        has(&m, "total", "3");
        b.ask(run("single", &[]));
        has(&b.ask(run("single", &[])), "attached", "1");
        b.finish_all();
        assert_eq!(b.fake.0.borrow().started.len(), 4);
        has(&b.ask(run("x", &["a", "b"])), "generation", "2");
    }

    #[test]
    fn versions() {
        let mut b = Bench::new();
        let path = b.folder.0.join("g");
        let program = |text: &str| {
            use std::os::unix::fs::PermissionsExt;
            fs::write(&path, format!("\x7fELF{text}")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            path.display().to_string()
        };
        let path = program("one");
        let submit = || {
            let mut m = request("run", "agent:1").with("name", "x");
            push_template(&mut m, &Template::Arguments(vec![path.clone(), "{}".into()]));
            push_limits(&mut m, &Limits { cpus: 1, jobs: Some(1), ..Limits::default() });
            m.with("item", "a").with("item", "b")
        };
        b.ask(submit());
        b.tick();
        let command = |l: &Launch| Order::decode(&fs::read_to_string(l.folder.join("order")).unwrap()).unwrap().command.remove(0);
        let first = command(&b.running()[0]);
        assert_eq!(fs::read(&first).unwrap(), b"\x7fELFone");
        program("two");
        assert!(b.ask(submit()).get("notice").unwrap().contains("batchli update x"));
        let m = b.ask(request("update", "agent:1").with("name", "x").with("program", &path));
        has(&m, "generation", "1");
        b.exit(&b.running()[0], 0);
        b.tick();
        assert_eq!(fs::read(command(&b.running()[0])).unwrap(), b"\x7fELFtwo", "the waiting item uses the new program");
        b.finish_all();
        has(&b.verb("results", "x", "agent:1"), "program_versions_mixed", "2");
        let m = b.ask(request("rerun", "agent:1").with("name", "x").with("program", &path));
        has(&m, "generation", "2");
        has(&m, "total", "2");
        b.finish_all();
        has(&b.verb("results", "x", "agent:1"), "shared", "2");
    }

    #[test]
    fn what_never_fits_is_refused_at_once() {
        let mut b = Bench::new();
        let l = Limits { cpus: 1, ..Limits::default() };
        for limits in [Limits { memory: Some(1 << 50), ..l.clone() }, Limits { cpus: 99, ..l.clone() }, Limits { gpus: 2, ..l }] {
            has(&b.ask(run_with("x", "agent:1", &["a"], limits)), "error", "too_large");
        }
        assert!(b.service.state.runs.is_empty());
    }

    #[test]
    fn mistakes_are_refused_with_a_hint() {
        let mut b = Bench::new();
        let mut m = request("run", "agent:1").with("name", "x").with("item", "a");
        push_limits(&mut m, &Limits { cpus: 1, ..Limits::default() });
        let mut wrong_column = m.clone();
        push_template(&mut wrong_column, &Template::Arguments(vec!["sh".into(), "{2}".into()]));
        has(&b.ask(wrong_column), "error", "item");
        push_template(&mut m, &Template::Arguments(vec!["/no/program".into()]));
        has(&b.ask(m), "error", "program");
        has(&b.ask(run("x", &["a"]).with("after", "none")), "error", "no_such_name");
        has(&b.ask(Message::new("nonsense")), "error", "bad_request");
        has(&b.verb("results", "none", "agent:1"), "error", "no_such_name");
        b.ask(run("x", &["a"]));
        let other = Message::new("results").with("project", "/q").with("submitter", "agent:1").with("name", "x");
        assert!(b.ask(other).get("hint").unwrap().ends_with("cd /p"));
        has(&b.verb("logs", "x", "agent:1"), "next", "batchli logs x a");
        has(&b.ask(request("logs", "agent:1").with("name", "x").with("item", "zz")), "error", "no_such_item");
        has(&b.ask(request("logs", "agent:1").with("name", "x").with("item", "a")), "not_started", "1");
    }

    #[test]
    fn waiting() {
        let mut b = Bench::new();
        b.ask(run("x", &["a", "b", "c"]));
        let wait = |b: &mut Bench, count: Option<u32>, timeout: Option<f64>| {
            let mut m = request("wait", "agent:1").with("name", "x");
            m.push_some("count", count);
            m.push_some("timeout", timeout);
            match b.service.handle(&m, b.now) {
                Answer::Later(w) => w,
                Answer::Now(m) => panic!("{m:?}"),
            }
        };
        let found = b.verb("find", "x", "agent:1");
        let (all, one, short) = (wait(&mut b, None, None), wait(&mut b, Some(1), None), wait(&mut b, Some(3), Some(5.0)));
        b.tick();
        assert!([&all, &one, &short].iter().all(|w| b.service.waited(w, b.now).is_none()));
        b.exit(&b.running()[0], 0);
        b.tick();
        has(&b.service.waited(&one, b.now).unwrap(), "count_reached", "1");
        assert!(b.service.waited(&all, b.now).is_none());
        has(&b.service.waited(&short, b.now + 10.0).unwrap(), "time_limit_reached", "1");
        b.finish_all();
        let m = b.service.waited(&all, b.now).unwrap();
        has(&m, "state", "done");
        assert_eq!(m.get("time_limit_reached"), None);
        // The number still means the first version when the name has gone to a newer one.
        b.verb("rerun", "x", "agent:1");
        let old = request("wait", "agent:1").with("name", "x").with("run", found.get("run").unwrap());
        let Answer::Later(w) = b.service.handle(&old, b.now) else { panic!("no waiter") };
        has(&b.service.waited(&w, b.now).unwrap(), "generation", "1");
    }

    #[test]
    fn waiting_ends_when_the_work_can_never_start() {
        let mut b = Bench::new();
        b.ask(run("a", &["1"]));
        b.ask(run("b", &["1"]).with("after", "a"));
        b.verb("kill", "a", "agent:1");
        b.tick();
        let m = b.service.waited(&Waiter { run: 2, count: None, deadline: None }, b.now).unwrap();
        has(&m, "waiting_for", "a, which was killed with batchli kill by agent:1");
    }

    #[test]
    fn what_cannot_be_started_fails_after_a_few_attempts() {
        let mut b = Bench::new();
        b.fake.0.borrow_mut().refuse = true;
        b.ask(run("x", &["a"]));
        (0..10).for_each(|_| b.tick());
        has(&b.verb("results", "x", "agent:1"), "failed_not_started", "1");
        let log = b.ask(request("logs", "agent:1").with("name", "x").with("item", "a"));
        let text = fs::read_to_string(Path::new(log.get("folder").unwrap()).join("stderr")).unwrap();
        assert!(text.contains("no room"));
    }

    #[test]
    fn a_shortage_of_memory_ends_one_restartable_job_which_runs_again_later() {
        let mut b = Bench::new();
        b.ask(run("x", &["a", "b"]));
        b.tick();
        let short = Room { memory_available: G, ..ROOM };
        for _ in 0..3 {
            b.now += 1.0;
            b.service.tick(short, b.now).unwrap();
        }
        let killed = b.fake.0.borrow().killed.clone();
        assert_eq!(killed.len(), 1, "one at a time");
        b.fake.0.borrow_mut().ended.insert(killed[0].clone(), End::default());
        b.tick();
        assert_eq!(b.running().len(), 1, "a pause follows");
        b.now += 100.0;
        b.tick();
        assert_eq!(b.running().len(), 2);
        has(&b.verb("results", "x", "agent:1"), "failed", "0");
    }

    #[test]
    fn the_peak_is_measured_and_learned() {
        let mut b = Bench::new();
        b.ask(run_with("x", "agent:1", &["a", "b"], Limits { cpus: 1, jobs: Some(1), ..Limits::default() }));
        b.tick();
        let l = b.running().remove(0);
        b.fake.0.borrow_mut().memory.insert(l.unit.clone(), 700 << 20);
        b.tick();
        b.fake.0.borrow_mut().memory.insert(l.unit.clone(), 10 << 20);
        b.tick();
        b.exit(&l, 0);
        b.tick();
        assert_eq!(b.running()[0].cap, (700 << 20) * 3 / 2);
    }

    #[test]
    fn a_full_disk_starts_nothing_and_loses_nothing() {
        let mut b = Bench::new();
        b.ask(run("x", &["a"]));
        b.service.tick(Room { disk_free: 0, ..ROOM }, b.now).unwrap();
        assert!(b.running().is_empty());
        has(&b.verb("results", "x", "agent:1"), "waiting_for", "disk space");
        assert!(b.ask(Message::new("status")).get("run").unwrap().contains("waiting_for=disk_space"));
        b.finish_all();
        has(&b.verb("results", "x", "agent:1"), "state", "done");
    }

    impl Bench {
        /// Let the cleaning thread finish, without a new round of cleaning.
        fn cleaned(&mut self) {
            for _ in 0..2000 {
                self.service.tick(ROOM, self.now).unwrap();
                if !self.service.cleaner.busy() && !self.service.trash {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            panic!("the cleaning does not end");
        }
        fn pass(&mut self, seconds: f64, room: Room) {
            self.now += seconds;
            self.service.tick(room, self.now).unwrap();
            self.cleaned();
        }
        fn attempt(&self, run: u64, item: u32, attempt: u32) -> PathBuf {
            attempt_folder(&self.service.root, &self.service.state.runs[&run], item, attempt)
        }
        /// A run with one finished and one failed item, both with output. Times are real, because those of files count.
        fn with_a_failure() -> Bench {
            let mut b = Bench::new();
            b.now = crate::computer::now();
            b.ask(run("x", &["a", "b"]));
            b.tick();
            for (launch, code) in b.running().iter().zip([0, 1]) {
                fs::write(launch.folder.join("output.partial/f"), "x").unwrap();
                fs::write(launch.folder.join("stdout"), "x").unwrap();
                b.exit(launch, code);
            }
            b.cleaned();
            b
        }
        /// The attempts of the finished and of the failed item.
        fn good_and_bad(&self) -> (PathBuf, PathBuf) {
            let both = [self.attempt(1, 0, 1), self.attempt(1, 1, 1)];
            let good = both.iter().position(|f| f.join("output").exists()).unwrap();
            (both[good].clone(), both[1 - good].clone())
        }
        /// Submit and finish a compiled program from a file `g`.
        fn compiled(&self, bytes: &str) -> Message {
            let path = self.folder.0.join("g");
            fs::write(&path, format!("\x7fELF {bytes}")).unwrap();
            fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
            let mut m = run("x", &["a"]);
            m.fields.retain(|(k, _)| k != "arg" && k != "shell" && k != "directory");
            m.with("directory", self.folder.0.display()).with("arg", "./g").with("arg", "{}")
        }
        fn copies(&self) -> usize {
            fs::read_dir(self.service.root.join("programs")).map_or(0, |d| d.count())
        }
    }
    const DAY: f64 = 86400.0;

    #[test]
    fn old_files_are_deleted_in_their_order_and_finished_outputs_are_kept() {
        let mut b = Bench::with_a_failure();
        let (good, bad) = b.good_and_bad();
        b.pass(6.0 * DAY, ROOM);
        assert!(bad.join("output.partial/f").exists());
        b.pass(2.0 * DAY, ROOM);
        assert!(!bad.join("output.partial").exists() && bad.join("stdout").exists());
        assert!(b.run_log(1).contains("deleted_old_files\trun=1\tfailed_outputs=1\tlogs=0"), "{}", b.run_log(1));
        b.pass(30.0 * DAY, ROOM);
        assert!(!bad.exists() && !good.join("stdout").exists());
        assert!(good.join("output/f").exists());
        // An agent that looks is told why there is nothing.
        let item = b.service.state.runs[&1].entries.iter().find(|e| e.attempts > 0 && e.status != batchli_core::state::Status::Done);
        let item = item.unwrap().item.text();
        let m = b.ask(request("logs", "agent:1").with("name", "x").with("item", item));
        assert!(m.get("notice").unwrap().contains("deleted") && m.get("output").is_none());
        assert!(m.all("history").any(|h| h.contains("deleted_old_files") && h.contains("rule=old")), "{m:?}");
        has(&b.verb("results", "x", "agent:1"), "done", "1");
    }

    #[test]
    fn a_short_disk_gives_up_more_but_not_what_is_fresh() {
        let mut b = Bench::with_a_failure();
        let (good, bad) = b.good_and_bad();
        b.pass(1800.0, NO_DISK);
        b.pass(100.0, NO_DISK);
        assert!(bad.join("output.partial/f").exists(), "somebody may be looking at it");
        b.pass(7200.0, NO_DISK);
        assert!(!bad.join("output.partial").exists() && bad.join("stdout").exists());
        b.pass(2.0 * DAY, NO_DISK);
        b.pass(100.0, NO_DISK);
        assert!(!bad.exists() && good.join("output/f").exists());
        assert!(b.run_log(1).contains("rule=the disk is short of space"));
    }

    #[test]
    fn a_run_that_starts_again_is_cleaned_again() {
        let mut b = Bench::with_a_failure();
        b.pass(8.0 * DAY, ROOM);
        b.pass(3700.0, ROOM);
        assert_eq!(b.run_log(1).matches("deleted_old_files").count(), 1, "not again and again");
        b.verb("retry", "x", "agent:1");
        assert!(b.service.cleaned.contains_key(&1));
        b.tick();
        assert!(!b.service.cleaned.contains_key(&1));
        let launch = b.running()[0].clone();
        assert!(launch.folder.ends_with("a2"));
        // Hours of work, and cleaning meanwhile: nothing of a run that has jobs is touched.
        b.pass(40.0 * DAY, ROOM);
        assert!(launch.folder.join("output.partial").exists() && launch.folder.join("order").exists());
    }

    #[test]
    fn checkpoints_go_when_the_item_is_finished() {
        let mut b = Bench::new();
        b.ask(run("x", &["a", "b"]));
        b.tick();
        let jobs = b.running();
        let states: Vec<PathBuf> = jobs.iter().map(|l| l.folder.with_file_name("state")).collect();
        states.iter().for_each(|s| fs::write(s.join("checkpoint"), "x").unwrap());
        b.exit(&jobs[0], 0);
        b.exit(&jobs[1], 1);
        b.cleaned();
        assert!(!states[0].exists() && states[1].join("checkpoint").exists());
        assert!(!b.service.root.join("trash").exists());
    }

    #[test]
    fn copies_of_programs_are_kept_while_they_are_needed() {
        let mut b = Bench::new();
        b.now = crate::computer::now();
        b.ask(b.compiled("one"));
        b.tick();
        // The first version still runs when the second one replaces it.
        fs::write(b.folder.0.join("g"), "\x7fELF two").unwrap();
        let update = Message::new("update").with("project", "/p").with("submitter", "agent:1").with("name", "x");
        let m = b.ask(update.with("directory", b.folder.0.display()).with("program", "./g"));
        assert!(m.get("error").is_none(), "{m:?}");
        b.pass(2.0 * DAY, ROOM);
        assert_eq!(b.copies(), 2);
        b.exit(&b.running()[0], 1);
        b.cleaned();
        b.pass(DAY, ROOM);
        assert_eq!(b.copies(), 1, "only the one that a retry would use");
        b.pass(8.0 * DAY, ROOM);
        assert_eq!(b.copies(), 0);
        assert_eq!(b.log().matches("deleted_program_copy").count(), 2);
        // The same program is copied again, and another one is not taken for it.
        fs::write(b.folder.0.join("g"), "\x7fELF three").unwrap();
        let m = b.verb("retry", "x", "agent:1");
        has(&m, "error", "program_deleted");
        assert!(m.get("hint").unwrap().contains("batchli update x --program ./g"), "{m:?}");
        fs::write(b.folder.0.join("g"), "\x7fELF two").unwrap();
        assert!(b.verb("retry", "x", "agent:1").get("error").is_none());
        assert_eq!(b.copies(), 2, "also the one of the refused attempt, until the next cleaning");
        b.finish_all();
        has(&b.verb("results", "x", "agent:1"), "state", "done");
        b.cleaned();
        b.pass(3700.0, ROOM);
        assert_eq!(b.copies(), 0, "finished work needs no copy");
    }

    #[test]
    fn stopped_work_keeps_its_program() {
        let mut b = Bench::new();
        b.now = crate::computer::now();
        assert_eq!(b.ask(b.compiled("one")).verb, "submitted");
        b.verb("stop", "x", "agent:1");
        b.pass(100.0 * DAY, ROOM);
        assert_eq!(b.copies(), 1);
        b.verb("kill", "x", "agent:1");
        b.pass(3700.0, ROOM);
        assert_eq!(b.copies(), 1, "a human may still change this");
        b.pass(8.0 * DAY, ROOM);
        assert_eq!(b.copies(), 0);
    }

    #[test]
    fn stopped_work_can_be_killed_by_its_owner() {
        let mut b = Bench::new();
        for name in ["x", "y"] {
            b.ask(run(name, &["a"]));
        }
        b.verb("stop", "x", "agent:1");
        has(&b.verb("kill", "x", "agent:2"), "error", "not_yours");
        has(&b.verb("kill", "x", "agent:1"), "state", "killed with batchli kill by agent:1");
        has(&b.verb("resume", "x", "agent:1"), "error", "killed");
        b.verb("stop", "y", "human");
        has(&b.verb("kill", "y", "agent:1"), "error", "ended_by_human");
        has(&b.verb("results", "y", "agent:1"), "stopped_by", "human");
        has(&b.verb("kill", "y", "human"), "state", "killed with batchli kill by human");
        // Finished work is not turned into killed work.
        b.ask(run("z", &["a"]));
        b.finish_all();
        has(&b.verb("kill", "z", "agent:1"), "state", "done");
    }

    #[test]
    fn deleting_on_request() {
        let mut b = Bench::with_a_failure();
        let (good, _) = b.good_and_bad();
        let delete = |by: &str| request("delete", by).with("name", "x");
        has(&b.ask(delete("agent:2")), "error", "not_yours");
        b.verb("rerun", "x", "agent:1");
        b.tick();
        let m = b.ask(delete("agent:1"));
        has(&m, "error", "not_ended");
        assert!(m.get("hint").unwrap().contains("--old"));
        assert!(good.join("output/f").exists());
        let m = b.ask(delete("agent:1").with("old", 1));
        has(&m, "versions_deleted", "1");
        assert!(!good.exists());
        assert!(b.run_log(1).contains("request") && b.run_log(1).contains("end\trun=1"), "its log stays");
        b.finish_all();
        b.cleaned();
        assert!(b.attempt(2, 0, 1).join("output").exists(), "the newest version was kept");
        has(&b.ask(delete("human")), "versions_deleted", "1");
        b.cleaned();
        assert!(!b.attempt(2, 0, 1).exists() && !b.service.root.join("trash").exists());
        // The results are still known, also after a restart, and the name can be used again.
        b.restart("boot1");
        let m = b.verb("results", "x", "agent:1");
        has(&m, "done", "2");
        has(&m, "compared_with_generation", "1");
        has(&b.ask(delete("agent:1")), "versions_deleted", "0");
        has(&b.verb("rerun", "x", "agent:1"), "generation", "3");
    }

    #[test]
    fn what_another_run_waits_for_is_not_deleted() {
        let mut b = Bench::new();
        b.ask(run("x", &["a"]));
        b.finish_all();
        b.ask(run("y", &["a"]).with("after", "x"));
        let m = b.verb("delete", "x", "agent:1");
        has(&m, "error", "needed");
        b.finish_all();
        has(&b.verb("delete", "x", "agent:1"), "versions_deleted", "1");
    }

    #[test]
    fn the_trash_of_an_earlier_service_is_emptied() {
        let mut b = Bench::new();
        fs::create_dir_all(b.service.root.join("trash/1/deep")).unwrap();
        b.restart("boot1");
        b.cleaned();
        assert!(!b.service.root.join("trash").exists());
    }

    #[test]
    fn a_program_that_removes_its_output_directory_has_failed() {
        let mut b = Bench::new();
        b.ask(run("x", &["a"]));
        b.tick();
        let l = b.running().remove(0);
        fs::remove_dir_all(l.folder.join("output.partial")).unwrap();
        b.exit(&l, 0);
        b.tick();
        has(&b.verb("results", "x", "agent:1"), "failed_error", "1");
    }

    /// The service is restarted after random steps, and every item must be counted exactly once.
    #[test]
    fn random_restarts_lose_and_repeat_nothing() {
        use batchli_core::random::Random;
        for seed in 0..10 {
            let (mut b, mut random) = (Bench::new(), Random::new(seed));
            let items: Vec<String> = (0..30).map(|i| i.to_string()).collect();
            b.ask(run("x", &items.iter().map(String::as_str).collect::<Vec<_>>()));
            let mut finished = 0;
            for _ in 0..2000 {
                b.tick();
                let running = b.running();
                if running.is_empty() {
                    break;
                }
                let l = &running[random.below(running.len() as u64) as usize];
                match random.below(4) {
                    0 => b.end(l, End::default()),
                    1 => b.end(l, End { memory_kill: true, ..End::default() }),
                    _ => {
                        b.exit(l, 0);
                        finished += 1;
                    }
                }
                if random.below(3) == 0 {
                    b.restart("boot1");
                }
            }
            let run = &b.service.state.runs[&1];
            // Memory kills may push an item to the largest cap, where it fails for good.
            assert_eq!(run.done, finished, "seed {seed}");
            assert_eq!(run.done + run.failed, 30, "seed {seed}");
            assert_eq!(b.fake.0.borrow().forgotten.len(), b.fake.0.borrow().started.len());
        }
    }
}
