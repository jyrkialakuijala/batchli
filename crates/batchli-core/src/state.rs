//! The queue. It changes only by `apply`, so replaying the journal gives the same state.

use crate::arguments::Limits;
use crate::estimate::Estimate;
use crate::event::{Ended, Event, Submission};
use crate::hash::{item_key, item_seed};
use crate::items::{Item, Template};
use crate::outcome::{next, Cause, Facts, Next};
use crate::random::splitmix64;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Waiting,
    Running(Attempt),
    Done,
    Failed(Cause),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Attempt {
    pub number: u32,
    pub started: f64,
    pub cap: u64,
    pub boot: String,
    /// The program version it started with: an update does not change what already runs.
    pub hash: Option<String>,
    /// It started outside the pool.
    pub tentative: bool,
    /// The part of its cap that is not in the pool. If there is any, the job ends when others need the memory.
    pub lent: u64,
    /// The cap that it started with.
    pub first_cap: u64,
}

impl Attempt {
    /// The part of the pool that it holds.
    pub fn granted(&self) -> u64 {
        self.cap.saturating_sub(self.lent)
    }
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub item: Item,
    pub status: Status,
    pub attempts: u32,
    /// The cap for the next attempt, after a memory kill.
    pub cap: Option<u64>,
    errors: u32,
    suspicions: u32,
    pub values: BTreeMap<String, String>,
    pub last: Option<Last>,
}

/// How the latest attempt ended.
#[derive(Clone, Debug, PartialEq)]
pub struct Last {
    pub attempt: u32,
    pub time: f64,
    pub cause: Cause,
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub peak: u64,
    pub elapsed: f64,
    pub cpu: f64,
    /// The hash of the program that ran.
    pub hash: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Hold {
    pub kill: bool,
    pub by: String,
    pub reason: String,
    pub time: f64,
}

#[derive(Clone, Debug)]
pub struct Run {
    pub id: u64,
    pub generation: u32,
    pub project: String,
    pub name: String,
    pub submitter: String,
    pub directory: String,
    pub template: Template,
    pub stored: Option<String>,
    pub hash: Option<String>,
    pub limits: Limits,
    pub after: Vec<u64>,
    pub environment: Vec<(String, String)>,
    pub secrets: Vec<String>,
    pub submitted: f64,
    /// False for a single command.
    pub has_items: bool,
    pub entries: Vec<Entry>,
    /// Waiting items, in the shuffled order that is the same in every generation.
    waiting: BTreeSet<(u64, u32)>,
    running: BTreeSet<u32>,
    pub done: u32,
    pub failed: u32,
    pub hold: Option<Hold>,
    /// When a person put it before all others, until it ends.
    pub promoted: Option<f64>,
}

/// Position in the shuffled order. It depends on the item only, so generations agree and added items fit in.
fn rank(key: &str) -> u64 {
    splitmix64(&mut item_seed(key))
}

impl Run {
    /// The same command may be run twice.
    pub fn restartable(&self) -> bool {
        self.has_items || self.limits.retries.is_some()
    }
    pub fn waiting(&self) -> usize {
        self.waiting.len()
    }
    pub fn first_waiting(&self) -> Option<u32> {
        self.waiting.first().map(|&(_, i)| i)
    }
    /// The next waiting items, in order.
    pub fn next_items(&self, count: usize) -> Vec<u32> {
        self.waiting.iter().take(count).map(|&(_, i)| i).collect()
    }
    pub fn running(&self) -> impl ExactSizeIterator<Item = u32> + '_ {
        self.running.iter().copied()
    }
    pub fn attempt(&self, item: u32) -> Option<&Attempt> {
        match &self.entries.get(item as usize)?.status {
            Status::Running(a) => Some(a),
            _ => None,
        }
    }
    /// Nothing runs, and nothing will unless somebody acts.
    pub fn ended(&self) -> bool {
        self.running.is_empty() && (self.waiting.is_empty() || self.hold.is_some())
    }
    pub fn killed(&self) -> bool {
        self.hold.as_ref().is_some_and(|h| h.kill)
    }
    /// One word, except after `batchli kill`: "killed" alone could also mean a signal from somewhere else.
    pub fn state_name(&self) -> String {
        let word = match (&self.hold, self.ended()) {
            (Some(h), true) if h.kill => return format!("killed with batchli kill by {}", h.by),
            (Some(_), true) => "stopped",
            (Some(_), false) => "stopping",
            (None, true) if self.failed > 0 => "failed",
            (None, true) => "done",
            (None, false) if self.running.is_empty() => "waiting",
            (None, false) => "running",
        };
        word.to_string()
    }
    /// The command for one item, with the service's copy of the program in place.
    pub fn command(&self, item: u32) -> Result<Vec<String>, String> {
        let entry = self.entries.get(item as usize).ok_or("no such item")?;
        if self.has_items { self.template.fill(&entry.item, item as usize + 1) } else { Ok(self.template.plain()) }
    }
    /// Programs share their history by name and argument pattern.
    pub fn history_key(&self) -> String {
        let mut words = self.template.words();
        if let (Template::Arguments(_), Some(first)) = (&self.template, words.first_mut()) {
            *first = first.rsplit('/').next().unwrap_or("").to_string();
        }
        format!("{}\n{}", self.project, words.join("\n"))
    }
    /// Whether anything can still run without a new decision by somebody: then its secrets are needed.
    pub fn unfinished(&self) -> bool {
        !self.running.is_empty() || (!self.waiting.is_empty() && !self.killed())
    }
    /// When something last happened to this run.
    pub fn latest(&self) -> f64 {
        let ends = self.entries.iter().filter_map(|e| e.last.as_ref()).map(|l| l.time);
        ends.chain(self.hold.as_ref().map(|h| h.time)).fold(self.submitted, f64::max)
    }
    /// Find an item by its text, or by its number when no item has that text.
    pub fn find_item(&self, text: &str) -> Option<u32> {
        if let Some(i) = self.entries.iter().position(|e| e.item.text() == text) {
            return Some(i as u32);
        }
        let n: usize = text.strip_prefix('#')?.parse().ok()?;
        (n >= 1 && n <= self.entries.len()).then(|| n as u32 - 1)
    }

    fn add_items(&mut self, items: &[Vec<String>]) {
        let mut have: HashSet<String> = self.entries.iter().map(|e| e.item.key.clone()).collect();
        let mut seen: HashMap<String, u32> = HashMap::new();
        for columns in items {
            let identity = columns.join("\t");
            let count = seen.entry(identity.clone()).or_insert(0);
            let key = item_key(&identity, *count);
            *count += 1;
            if !have.insert(key.clone()) {
                continue;
            }
            self.push(Item { columns: columns.clone(), key });
        }
    }

    fn push(&mut self, item: Item) {
        let index = self.entries.len() as u32;
        self.waiting.insert((rank(&item.key), index));
        self.entries.push(Entry {
            item,
            status: Status::Waiting,
            attempts: 0,
            cap: None,
            errors: 0,
            suspicions: 0,
            values: BTreeMap::new(),
            last: None,
        });
    }
}

#[derive(Clone, Debug, Default)]
pub struct State {
    pub runs: BTreeMap<u64, Run>,
    /// The generations of each experiment, oldest first.
    names: HashMap<(String, String), Vec<u64>>,
    history: HashMap<String, Estimate>,
    /// Runs that have not ended. Everything periodic looks only at these.
    active: BTreeSet<u64>,
}

impl State {
    pub fn next_id(&self) -> u64 {
        self.runs.last_key_value().map_or(1, |(id, _)| id + 1)
    }

    /// The generations of an experiment, oldest first.
    pub fn generations(&self, project: &str, name: &str) -> &[u64] {
        self.names.get(&(project.to_string(), name.to_string())).map_or(&[], Vec::as_slice)
    }

    pub fn newest(&self, project: &str, name: &str) -> Option<&Run> {
        self.generations(project, name).last().and_then(|id| self.runs.get(id))
    }

    /// The generation before this one, to compare with.
    pub fn previous(&self, run: &Run) -> Option<&Run> {
        let all = self.generations(&run.project, &run.name);
        let at = all.iter().position(|&id| id == run.id)?;
        at.checked_sub(1).and_then(|i| self.runs.get(&all[i]))
    }

    pub fn active(&self) -> impl Iterator<Item = &Run> {
        self.active.iter().filter_map(|id| self.runs.get(id))
    }

    pub fn estimate(&self, run: &Run) -> Option<&Estimate> {
        self.history.get(&run.history_key())
    }

    /// All runs that this one waits for have ended by themselves.
    pub fn may_start(&self, run: &Run) -> bool {
        self.blocker(run).is_none()
    }

    pub fn blocker(&self, run: &Run) -> Option<&Run> {
        run.after.iter().filter_map(|id| self.runs.get(id)).find(|r| !r.ended() || r.hold.is_some())
    }

    /// Whether an event can happen now. A refused event must not reach the journal.
    pub fn check(&self, event: &Event) -> Result<(), String> {
        let id = event.run();
        if let Event::Submitted(s) = event {
            if s.run != self.next_id() {
                return Err(format!("run {id} is out of order"));
            }
            if s.after.iter().any(|a| !self.runs.contains_key(a)) {
                return Err(format!("run {id} waits for a run that does not exist"));
            }
            return Ok(());
        }
        let run = self.runs.get(&id).ok_or_else(|| format!("there is no run {id}"))?;
        match event {
            Event::Started { item, attempt, .. } => {
                let entry = run.entries.get(*item as usize).ok_or_else(|| format!("run {id} has no item {item}"))?;
                if entry.status != Status::Waiting || *attempt != entry.attempts + 1 {
                    return Err(format!("item {item} of run {id} cannot start attempt {attempt}"));
                }
            }
            Event::Raised { item, attempt, cap, lent, .. } => {
                let now = run.attempt(*item).filter(|a| a.number == *attempt);
                if now.is_none_or(|a| *cap < a.cap || lent > cap) {
                    return Err(format!("the cap of attempt {attempt} of item {item} of run {id} cannot become {cap}"));
                }
            }
            Event::Ended(e) => {
                if run.attempt(e.item).map(|a| a.number) != Some(e.attempt) {
                    return Err(format!("attempt {} of item {} of run {id} is not running", e.attempt, e.item));
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub fn apply(&mut self, event: &Event) -> Result<(), String> {
        self.check(event)?;
        let id = event.run();
        match event {
            Event::Submitted(s) => self.submit(s),
            Event::Ended(e) => self.end(e),
            _ => {
                let run = self.runs.get_mut(&id).ok_or("no such run")?;
                match event {
                    Event::Extended { items, .. } => run.add_items(items),
                    Event::Started { item, attempt, time, cap, boot, tentative, .. } => {
                        let entry = &mut run.entries[*item as usize];
                        run.waiting.remove(&(rank(&entry.item.key), *item));
                        run.running.insert(*item);
                        entry.attempts = *attempt;
                        entry.status = Status::Running(Attempt {
                            number: *attempt,
                            started: *time,
                            cap: *cap,
                            boot: boot.clone(),
                            hash: run.hash.clone(),
                            tentative: *tentative,
                            lent: if *tentative { *cap } else { 0 },
                            first_cap: *cap,
                        });
                    }
                    Event::Raised { item, cap, lent, .. } => {
                        if let Status::Running(a) = &mut run.entries[*item as usize].status {
                            (a.cap, a.lent) = (*cap, *lent);
                        }
                    }
                    Event::Held { kill, by, reason, time, .. } => {
                        run.promoted = None;
                        // A later stop does not turn a kill into something that can be resumed, nor change who did it.
                        if *kill || !run.killed() {
                            run.hold = Some(Hold { kill: *kill, by: by.clone(), reason: reason.clone(), time: *time });
                        }
                    }
                    Event::Resumed { .. } => run.hold = None,
                    Event::Promoted { on, time, .. } => run.promoted = on.then_some(*time),
                    Event::Retried { .. } => {
                        for (i, entry) in run.entries.iter_mut().enumerate() {
                            if matches!(entry.status, Status::Failed(_)) {
                                entry.status = Status::Waiting;
                                (entry.errors, entry.suspicions) = (0, 0);
                                run.waiting.insert((rank(&entry.item.key), i as u32));
                            }
                        }
                        run.failed = 0;
                    }
                    Event::Updated { program, stored, hash, .. } => {
                        let old = run.history_key();
                        run.template.replace_program(program)?;
                        run.stored = stored.clone();
                        run.hash = hash.clone();
                        let new = run.history_key();
                        self.inherit(&old, new);
                    }
                    Event::Submitted(_) | Event::Ended(_) => {}
                }
            }
        }
        match self.runs.get(&id) {
            Some(run) if !run.ended() => self.active.insert(id),
            _ => self.active.remove(&id),
        };
        Ok(())
    }

    /// A new version starts from the history of its predecessor, with a wider margin.
    fn inherit(&mut self, old: &str, new: String) {
        let mut estimate = self.history.get(&new).or_else(|| self.history.get(old)).cloned().unwrap_or_default();
        estimate.program_changed();
        self.history.insert(new, estimate);
    }

    fn submit(&mut self, s: &Submission) {
        let ids = self.names.entry((s.project.clone(), s.name.clone())).or_default();
        let predecessor = ids.last().copied();
        ids.push(s.run);
        let mut run = Run {
            id: s.run,
            generation: ids.len() as u32,
            project: s.project.clone(),
            name: s.name.clone(),
            submitter: s.submitter.clone(),
            directory: s.directory.clone(),
            template: s.template.clone(),
            stored: s.stored.clone(),
            hash: s.hash.clone(),
            limits: s.limits.clone(),
            after: s.after.clone(),
            environment: s.environment.clone(),
            secrets: s.secrets.clone(),
            submitted: s.time,
            has_items: !s.items.is_empty(),
            entries: Vec::with_capacity(s.items.len().max(1)),
            waiting: BTreeSet::new(),
            running: BTreeSet::new(),
            done: 0,
            failed: 0,
            hold: None,
            promoted: None,
        };
        if run.has_items {
            run.add_items(&s.items);
        } else {
            run.push(Item { columns: vec![], key: item_key("", 0) });
        }
        if let Some(old) = predecessor.and_then(|id| self.runs.get(&id)).filter(|old| old.hash != run.hash) {
            let old = old.history_key();
            self.inherit(&old, run.history_key());
        }
        self.runs.insert(run.id, run);
    }

    fn end(&mut self, e: &Ended) {
        let Some(run) = self.runs.get_mut(&e.run) else { return };
        let restartable = run.restartable();
        let estimate = self.history.entry(run.history_key()).or_default();
        let cap = run.attempt(e.item).map_or(0, |a| a.cap);
        // It has shown that it needs more than its first cap.
        let raised = run.attempt(e.item).filter(|a| a.cap > a.first_cap).map(|a| a.cap);
        let hash = run.attempt(e.item).and_then(|a| a.hash.clone());
        match e.cause {
            Cause::Ok => {
                estimate.learn_memory(e.peak);
                estimate.learn_duration(e.elapsed);
            }
            Cause::MemoryCap => estimate.learn_memory(e.peak.max(cap)),
            _ => {}
        }
        let entry = &mut run.entries[e.item as usize];
        match e.cause {
            Cause::Error | Cause::Timeout | Cause::NotStarted => entry.errors += 1,
            Cause::Suspect => entry.suspicions += 1,
            _ => {}
        }
        let facts = Facts {
            restartable,
            errors: entry.errors,
            retries: run.limits.retries.unwrap_or(0),
            suspicions: entry.suspicions,
            progress: e.progress,
            cap,
            largest: estimate.largest(),
            most: e.most,
        };
        entry.last = Some(Last {
            attempt: e.attempt,
            time: e.time,
            cause: e.cause,
            code: e.code,
            signal: e.signal,
            peak: e.peak,
            elapsed: e.elapsed,
            cpu: e.cpu,
            hash,
        });
        run.running.remove(&e.item);
        match next(e.cause, &facts) {
            Next::Complete => {
                entry.status = Status::Done;
                entry.values = e.values.clone();
                run.done += 1;
            }
            Next::Again { cap } => {
                entry.status = Status::Waiting;
                entry.cap = cap.or(raised).or(entry.cap);
                run.waiting.insert((rank(&entry.item.key), e.item));
            }
            Next::Failed(cause) => {
                entry.status = Status::Failed(cause);
                run.failed += 1;
            }
        }
        if run.ended() {
            run.promoted = None;
        }
    }
}

/// Builders shared by the tests of this crate.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    pub const G: u64 = 1 << 30;

    pub fn updated(run: u64, program: String) -> Event {
        Event::Updated { run, by: "agent:1".into(), program, stored: None, hash: Some("v2".into()), time: 1.0 }
    }

    pub fn submission(state: &State, project: &str, name: &str, items: usize) -> Submission {
        Submission {
            run: state.next_id(),
            project: project.into(),
            name: name.into(),
            submitter: "agent:1".into(),
            directory: project.into(),
            template: Template::Arguments(vec!["./g".into(), "{}".into()]),
            stored: None,
            hash: Some("v1".into()),
            items: (0..items).map(|i| vec![i.to_string()]).collect(),
            limits: Limits { cpus: 1, ..Limits::default() },
            after: vec![],
            environment: vec![],
            secrets: vec![],
            time: 1000.0 + state.next_id() as f64,
        }
    }

    pub fn submit(state: &mut State, s: Submission) -> u64 {
        let id = s.run;
        state.apply(&Event::Submitted(Box::new(s))).unwrap();
        id
    }

    pub fn start(state: &mut State, run: u64, item: u32, cap: u64) -> u32 {
        let attempt = state.runs[&run].entries[item as usize].attempts + 1;
        state.apply(&Event::Started { run, item, attempt, time: 2000.0, cap, boot: "b".into(), tentative: false }).unwrap();
        attempt
    }

    pub fn ended(state: &State, run: u64, item: u32, cause: Cause) -> Ended {
        Ended {
            run,
            item,
            attempt: state.runs[&run].entries[item as usize].attempts,
            time: 2010.0,
            cause,
            code: None,
            signal: None,
            peak: G,
            elapsed: 10.0,
            cpu: 9.0,
            progress: false,
            most: 64 * G,
            values: BTreeMap::new(),
        }
    }

    pub fn end(state: &mut State, run: u64, item: u32, cause: Cause) {
        let e = ended(state, run, item, cause);
        state.apply(&Event::Ended(Box::new(e))).unwrap();
    }

    pub fn end_with(state: &mut State, run: u64, item: u32, key: &str, value: &str) {
        let mut e = ended(state, run, item, Cause::Ok);
        e.values.insert(key.into(), value.into());
        state.apply(&Event::Ended(Box::new(e))).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::random::Random;

    fn held(run: u64, kill: bool) -> Event {
        Event::Held { run, kill, by: "human".into(), reason: "r".into(), time: 1.0 }
    }

    #[test]
    fn a_raised_cap_counts_and_is_kept_for_the_next_attempt() {
        for cause in [Cause::NeedsRoom, Cause::Lost, Cause::MemoryCap] {
            let mut s = State::default();
            let sub = submission(&s, "/p", "x", 1);
            let id = submit(&mut s, sub);
            start(&mut s, id, 0, G);
            let raise = |attempt, cap, lent| Event::Raised { run: id, item: 0, attempt, time: 1.0, cap, lent };
            for wrong in [raise(2, 2 * G, 0), raise(1, G / 2, 0), raise(1, 2 * G, 3 * G)] {
                assert!(s.apply(&wrong).is_err(), "{wrong:?}");
            }
            s.apply(&raise(1, 5 * G, G)).unwrap();
            let a = s.runs[&id].attempt(0).unwrap();
            assert_eq!((a.cap, a.granted(), a.first_cap, a.tentative), (5 * G, 4 * G, G, false));
            end(&mut s, id, 0, cause);
            let next = if cause == Cause::MemoryCap { 10 * G } else { 5 * G };
            assert_eq!(s.runs[&id].entries[0].cap, Some(next));
            assert!(s.apply(&raise(1, 9 * G, 0)).is_err(), "it does not run");
        }
    }

    #[test]
    fn a_run_goes_from_waiting_to_done() {
        let mut s = State::default();
        let sub = submission(&s, "/p", "x", 2);
        let id = submit(&mut s, sub);
        assert_eq!((s.runs[&id].state_name().as_str(), s.runs[&id].waiting()), ("waiting", 2));
        start(&mut s, id, 0, G);
        assert_eq!((s.runs[&id].state_name().as_str(), s.runs[&id].running().len()), ("running", 1));
        end(&mut s, id, 0, Cause::Ok);
        start(&mut s, id, 1, G);
        assert_eq!(s.active().count(), 1);
        end(&mut s, id, 1, Cause::Ok);
        assert_eq!((s.runs[&id].state_name().as_str(), s.runs[&id].done), ("done", 2));
        assert_eq!(s.active().count(), 0);
    }

    #[test]
    fn the_order_is_shuffled_and_the_same_in_every_generation() {
        let mut s = State::default();
        let order = |s: &State, id| s.runs[&id].waiting.iter().map(|&(_, i)| i).collect::<Vec<_>>();
        let sub = submission(&s, "/p", "x", 50);
        let a = submit(&mut s, sub);
        let sub = submission(&s, "/p", "x", 50);
        let b = submit(&mut s, sub);
        assert_eq!(order(&s, a), order(&s, b));
        assert_ne!(order(&s, a), (0..50).collect::<Vec<_>>());
        // Early items must be a fair sample: the first half of the order has about half of the first half of the list.
        let early = order(&s, a)[..25].iter().filter(|&&i| i < 25).count();
        assert!((6..=19).contains(&early), "{early}");
    }

    #[test]
    fn generations_are_counted_by_project_and_name() {
        let mut s = State::default();
        for (project, name) in [("/p", "x"), ("/q", "x"), ("/p", "y"), ("/p", "x")] {
            let sub = submission(&s, project, name, 1);
            submit(&mut s, sub);
        }
        assert_eq!(s.newest("/p", "x").unwrap().generation, 2);
        assert_eq!(s.newest("/q", "x").unwrap().generation, 1);
        assert_eq!(s.previous(s.newest("/p", "x").unwrap()).unwrap().id, 1);
        assert!(s.previous(s.newest("/q", "x").unwrap()).is_none());
        assert!(s.newest("/p", "z").is_none());
    }

    #[test]
    fn added_items_run_only_once() {
        let mut s = State::default();
        let sub = submission(&s, "/p", "x", 2);
        let id = submit(&mut s, sub);
        for i in 0..2 {
            start(&mut s, id, i, G);
            end(&mut s, id, i, Cause::Ok);
        }
        let items = vec![vec!["1".into()], vec!["2".into()], vec!["2".into()]];
        s.apply(&Event::Extended { run: id, by: "agent:1".into(), items, time: 1.0 }).unwrap();
        assert_eq!((s.runs[&id].entries.len(), s.runs[&id].waiting()), (4, 2));
        assert_eq!(s.active().count(), 1);
    }

    #[test]
    fn repeated_items_are_separate() {
        let mut s = State::default();
        let sub = Submission { items: vec![vec!["a".into()]; 3], ..submission(&s, "/p", "x", 0) };
        let id = submit(&mut s, sub);
        assert_eq!(s.runs[&id].entries.len(), 3);
    }

    #[test]
    fn a_memory_kill_raises_the_cap_of_the_next_attempt() {
        let mut s = State::default();
        let sub = submission(&s, "/p", "x", 1);
        let id = submit(&mut s, sub);
        start(&mut s, id, 0, G);
        end(&mut s, id, 0, Cause::MemoryCap);
        assert_eq!(s.runs[&id].entries[0].cap, Some(2 * G));
        assert_eq!(s.runs[&id].state_name().as_str(), "waiting");
        assert!(s.estimate(&s.runs[&id]).unwrap().largest() >= G);
        // The raised cap survives an interruption for another reason.
        start(&mut s, id, 0, 2 * G);
        end(&mut s, id, 0, Cause::NeedsRoom);
        assert_eq!(s.runs[&id].entries[0].cap, Some(2 * G));
    }

    #[test]
    fn failures_can_be_retried() {
        let mut s = State::default();
        let sub = submission(&s, "/p", "x", 3);
        let id = submit(&mut s, sub);
        for (i, cause) in [Cause::Ok, Cause::Error, Cause::Timeout].into_iter().enumerate() {
            start(&mut s, id, i as u32, G);
            end(&mut s, id, i as u32, cause);
        }
        assert_eq!((s.runs[&id].state_name().as_str(), s.runs[&id].failed), ("failed", 2));
        s.apply(&Event::Retried { run: id, by: "agent:1".into(), time: 1.0 }).unwrap();
        assert_eq!((s.runs[&id].failed, s.runs[&id].waiting(), s.runs[&id].done), (0, 2, 1));
        start(&mut s, id, 1, G);
        end(&mut s, id, 1, Cause::Error);
        assert_eq!(s.runs[&id].failed, 1, "a retry starts with a clean count of errors");
    }

    #[test]
    fn the_latest_change_of_a_run() {
        let mut s = State::default();
        let sub = submission(&s, "/p", "x", 2);
        let id = submit(&mut s, sub);
        assert_eq!(s.runs[&id].latest(), 1001.0, "its submission");
        start(&mut s, id, 0, G);
        end(&mut s, id, 0, Cause::Ok);
        assert_eq!(s.runs[&id].latest(), 2010.0);
        let hold = |time| Event::Held { run: id, kill: false, by: "human".into(), reason: String::new(), time };
        s.apply(&hold(3000.0)).unwrap();
        assert_eq!(s.runs[&id].latest(), 3000.0);
    }

    #[test]
    fn retries_are_counted_per_item() {
        let mut s = State::default();
        let mut sub = submission(&s, "/p", "x", 1);
        sub.limits.retries = Some(2);
        let id = submit(&mut s, sub);
        for _ in 0..2 {
            start(&mut s, id, 0, G);
            end(&mut s, id, 0, Cause::Error);
            assert_eq!(s.runs[&id].waiting(), 1);
        }
        start(&mut s, id, 0, G);
        end(&mut s, id, 0, Cause::Error);
        assert_eq!(s.runs[&id].entries[0].status, Status::Failed(Cause::Error));
    }

    #[test]
    fn stop_keeps_the_rest_for_resume() {
        let mut s = State::default();
        let sub = submission(&s, "/p", "x", 3);
        let id = submit(&mut s, sub);
        start(&mut s, id, 0, G);
        s.apply(&held(id, false)).unwrap();
        assert_eq!(s.runs[&id].state_name().as_str(), "stopping");
        end(&mut s, id, 0, Cause::OnRequest);
        assert_eq!(s.runs[&id].state_name().as_str(), "stopped");
        assert_eq!(s.active().count(), 0);
        s.apply(&Event::Resumed { run: id, by: "human".into(), time: 1.0 }).unwrap();
        assert_eq!((s.runs[&id].state_name().as_str(), s.runs[&id].waiting()), ("waiting", 3));
        assert_eq!(s.active().count(), 1);
    }

    #[test]
    fn a_kill_stays_a_kill() {
        let mut s = State::default();
        let sub = submission(&s, "/p", "x", 1);
        let id = submit(&mut s, sub);
        s.apply(&held(id, true)).unwrap();
        s.apply(&held(id, false)).unwrap();
        assert_eq!(s.runs[&id].state_name().as_str(), "killed with batchli kill by human");
    }

    #[test]
    fn a_single_command() {
        let mut s = State::default();
        let sub = Submission { items: vec![], ..submission(&s, "/p", "x", 0) };
        let id = submit(&mut s, sub);
        assert!(!s.runs[&id].restartable());
        assert_eq!(s.runs[&id].command(0).unwrap(), ["./g", "{}"]);
        start(&mut s, id, 0, G);
        end(&mut s, id, 0, Cause::Lost);
        assert_eq!(s.runs[&id].state_name().as_str(), "failed");
    }

    #[test]
    fn impossible_events_are_refused_and_change_nothing() {
        let mut s = State::default();
        let sub = submission(&s, "/p", "x", 1);
        let id = submit(&mut s, sub.clone());
        assert!(s.apply(&Event::Submitted(Box::new(sub))).is_err());
        let started = |item, attempt| Event::Started { run: id, item, attempt, time: 1.0, cap: 1, boot: "b".into(), tentative: false };
        assert!(s.apply(&started(5, 1)).is_err());
        assert!(s.apply(&started(0, 2)).is_err());
        let early = Ended { attempt: 1, ..ended(&s, id, 0, Cause::Ok) };
        assert!(s.apply(&Event::Ended(Box::new(early))).is_err());
        assert!(s.apply(&Event::Retried { run: 99, by: "agent:1".into(), time: 1.0 }).is_err());
        start(&mut s, id, 0, G);
        assert!(s.apply(&started(0, 2)).is_err(), "already running");
        end(&mut s, id, 0, Cause::Ok);
        let twice = ended(&s, id, 0, Cause::Ok);
        assert!(s.apply(&Event::Ended(Box::new(twice))).is_err(), "an item counts only once");
        assert_eq!(s.runs[&id].done, 1);
    }

    #[test]
    fn waiting_for_another_run() {
        let mut s = State::default();
        let sub = submission(&s, "/p", "a", 1);
        let a = submit(&mut s, sub);
        let sub = Submission { after: vec![a], ..submission(&s, "/p", "b", 1) };
        let b = submit(&mut s, sub);
        assert!(!s.may_start(&s.runs[&b]));
        start(&mut s, a, 0, G);
        end(&mut s, a, 0, Cause::Error);
        assert!(s.may_start(&s.runs[&b]), "a failed item does not hold up what follows");
        s.apply(&Event::Retried { run: a, by: "agent:1".into(), time: 1.0 }).unwrap();
        s.apply(&held(a, true)).unwrap();
        assert_eq!(s.blocker(&s.runs[&b]).unwrap().id, a, "after a kill it must not start");
        let bad = Submission { after: vec![77], ..submission(&s, "/p", "c", 1) };
        assert!(s.apply(&Event::Submitted(Box::new(bad))).is_err());
    }

    #[test]
    fn an_update_keeps_results_and_history() {
        let mut s = State::default();
        let sub = submission(&s, "/p", "x", 2);
        let id = submit(&mut s, sub);
        start(&mut s, id, 0, G);
        end(&mut s, id, 0, Cause::Ok);
        let update = updated(id, "/new/h".into());
        s.apply(&update).unwrap();
        let run = &s.runs[&id];
        assert_eq!((run.done, run.waiting()), (1, 1));
        assert_eq!(run.command(1).unwrap(), ["/new/h", "1"]);
        assert_eq!(run.entries[0].last.as_ref().unwrap().hash.as_deref(), Some("v1"));
        assert_eq!(s.estimate(run).unwrap().largest(), G);
    }

    #[test]
    fn an_item_that_runs_during_an_update_belongs_to_the_old_version() {
        let mut s = State::default();
        let sub = submission(&s, "/p", "x", 2);
        let id = submit(&mut s, sub);
        start(&mut s, id, 0, G);
        let update = updated(id, "/new/h".into());
        s.apply(&update).unwrap();
        start(&mut s, id, 1, G);
        end(&mut s, id, 0, Cause::Ok);
        end(&mut s, id, 1, Cause::Ok);
        let version = |i: usize| s.runs[&id].entries[i].last.as_ref().unwrap().hash.clone().unwrap();
        assert_eq!((version(0), version(1)), ("v1".into(), "v2".into()));
    }

    #[test]
    fn a_new_generation_inherits_what_was_learned() {
        let mut s = State::default();
        let sub = submission(&s, "/p", "x", 1);
        let a = submit(&mut s, sub);
        start(&mut s, a, 0, G);
        end(&mut s, a, 0, Cause::Ok);
        let mut sub = submission(&s, "/p", "x", 1);
        sub.template = Template::Arguments(vec!["./g2".into(), "{}".into()]);
        sub.hash = Some("v2".into());
        let b = submit(&mut s, sub);
        assert_eq!(s.estimate(&s.runs[&b]).unwrap().largest(), G);
    }

    #[test]
    fn items_are_found_by_text_then_by_number() {
        let mut s = State::default();
        let items = vec![vec!["7".into()], vec!["50".into(), "a.png".into()]];
        let sub = Submission { items, ..submission(&s, "/p", "x", 0) };
        let id = submit(&mut s, sub);
        let run = &s.runs[&id];
        assert_eq!(run.find_item("7"), Some(0));
        assert_eq!(run.find_item("50 a.png"), Some(1));
        assert_eq!(run.find_item("#2"), Some(1));
        for none in ["8", "#0", "#3", "#x"] {
            assert_eq!(run.find_item(none), None, "{none}");
        }
    }

    /// Random histories: the counts always agree with the items, and a replay gives the same state.
    #[test]
    fn random_histories_keep_their_books() {
        for seed in 0..200 {
            let mut random = Random::new(seed);
            let (mut s, mut journal) = (State::default(), Vec::new());
            for step in 0..150 {
                let time = f64::from(step);
                let runs = s.runs.len() as u64;
                let event = if runs == 0 || random.below(12) == 0 {
                    let name = ["x", "y"][random.below(2) as usize];
                    let count = random.below(5) as usize;
                    Event::Submitted(Box::new(submission(&s, "/p", name, count)))
                } else {
                    let run = 1 + random.below(runs);
                    let item = random.below(s.runs[&run].entries.len() as u64) as u32;
                    match random.below(12) {
                        0..=4 => {
                            let attempt = s.runs[&run].entries[item as usize].attempts + 1;
                            Event::Started { run, item, attempt, time, cap: G, boot: "b".into(), tentative: false }
                        }
                        5..=8 => {
                            let causes = [Cause::Ok, Cause::Error, Cause::MemoryCap, Cause::Lost, Cause::OnRequest, Cause::Suspect];
                            Event::Ended(Box::new(ended(&s, run, item, causes[random.below(6) as usize])))
                        }
                        9 => Event::Held { run, kill: false, by: "a".into(), reason: String::new(), time },
                        10 => Event::Resumed { run, by: "a".into(), time },
                        _ => Event::Retried { run, by: "human".into(), time },
                    }
                };
                if s.apply(&event).is_ok() {
                    journal.push(event);
                }
                for run in s.runs.values() {
                    let count = |f: fn(&Status) -> bool| run.entries.iter().filter(|e| f(&e.status)).count();
                    assert_eq!(count(|x| *x == Status::Waiting), run.waiting());
                    assert_eq!(count(|x| matches!(x, Status::Running(_))), run.running().len());
                    assert_eq!(count(|x| *x == Status::Done), run.done as usize);
                    assert_eq!(count(|x| matches!(x, Status::Failed(_))), run.failed as usize);
                    assert_eq!(s.active.contains(&run.id), !run.ended());
                }
            }
            let mut again = State::default();
            for event in &journal {
                let decoded = Event::decode(&crate::message::Message::decode_line(&event.encode().encode_line()).unwrap()).unwrap();
                again.apply(&decoded).unwrap();
            }
            assert_eq!(format!("{:?}", again.runs), format!("{:?}", s.runs), "seed {seed}");
        }
    }
}
