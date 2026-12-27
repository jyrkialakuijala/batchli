//! Recorded jobs once more, under the rules of this version: `--journal FILE`. Submissions, stops and the outcome of each
//! item are those of the journal; when an item starts, and with which cap, is decided anew.

use crate::world::Settings;
use batchli::{journal, log, server, statistics};
use batchli_core::event::{Ended, Event};
use batchli_core::outcome::Cause;
use batchli_core::random::Random;
use batchli_core::schedule::{Config, Measured, Scheduler};
use batchli_core::state::State;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

/// The scheduler is asked at every change, and while something waits this often.
const ROUND: f64 = 10.0;
/// Memory of programs outside Batchli, where the statistics do not tell it.
const OUTSIDE: f64 = 20.0 * 1073741824.0;
/// When a job that needs more than its cap reaches it, as a part of its duration.
const REACHES_CAP: f64 = 0.5;
/// Seconds by which submissions are shifted at most.
const SHIFT: f64 = 60.0;

/// What an item needs, whatever the scheduler does.
#[derive(Clone, Debug)]
struct Need {
    duration: f64,
    memory: u64,
    cpu: f64,
    cause: Cause,
}

/// The needs of all items that ended, and the median duration of each run for the others.
fn needs(events: &[Event]) -> (HashMap<(u64, u32), Need>, HashMap<u64, f64>) {
    let mut needs: HashMap<(u64, u32), Need> = HashMap::new();
    let mut durations: HashMap<u64, Vec<f64>> = HashMap::new();
    for event in events {
        let Event::Ended(e) = event else { continue };
        // The last attempt that ended because of the program itself tells its duration. A kill tells the least memory.
        let own = matches!(e.cause, Cause::Ok | Cause::Error | Cause::Timeout);
        let need = needs.entry((e.run, e.item)).or_insert(Need { duration: e.elapsed, memory: 0, cpu: e.cpu, cause: Cause::Ok });
        need.memory = need.memory.max(if e.cause == Cause::MemoryCap { e.peak + e.peak / 50 } else { e.peak });
        if own {
            (need.duration, need.cpu, need.cause) = (e.elapsed, e.cpu, e.cause);
            durations.entry(e.run).or_default().push(e.elapsed);
        } else {
            need.duration = need.duration.max(e.elapsed);
        }
    }
    let middle = |mut d: Vec<f64>| {
        d.sort_by(f64::total_cmp);
        d[d.len() / 2]
    };
    (needs, durations.into_iter().map(|(run, d)| (run, middle(d))).collect())
}

/// Memory used outside Batchli over time, from the statistics.
fn outside(path: &Path) -> Vec<(f64, f64)> {
    let Some(root) = path.parent() else { return Vec::new() };
    let mut total = 0.0;
    let mut all = Vec::new();
    for (time, m) in log::read(root, statistics::FILE) {
        let number = |key: &str| m.get(key).and_then(|v| v.parse::<f64>().ok());
        total = number("memory").unwrap_or(total);
        if let (Some(available), Some(used)) = (number("memory_available"), number("memory_used")) {
            all.push((time, (total - available - used).max(0.0)));
        }
    }
    all
}

/// The events, and the memory used outside Batchli at certain times.
type Recorded<'a> = (&'a [Event], &'a [(f64, f64)]);

#[derive(Debug, Default)]
pub struct Result {
    /// By run: from submission to the last end, and to the first start.
    pub turnaround: BTreeMap<u64, f64>,
    pub wait: BTreeMap<u64, f64>,
    pub capped: u32,
    pub relieved: u32,
    pub tentative: u32,
    pub raised: u32,
    /// Seconds of attempts that did not count, without those that somebody stopped.
    pub lost: f64,
}

/// When runs ended and started. Runs that somebody stopped, or that wait for others, say little about the scheduler.
fn measure(state: &State, first: &HashMap<u64, f64>) -> Result {
    let mut result = Result::default();
    for r in state.runs.values().filter(|r| r.ended() && r.hold.is_none() && r.after.is_empty()) {
        result.turnaround.insert(r.id, r.latest() - r.submitted);
        result.wait.extend(first.get(&r.id).map(|t| (r.id, t - r.submitted)));
    }
    result
}

fn recorded(events: &[Event]) -> std::result::Result<Result, String> {
    let (mut state, mut first) = (State::default(), HashMap::new());
    let (mut capped, mut relieved, mut tentative, mut raised, mut lost) = (0, 0, 0, 0, 0.0);
    for event in events {
        state.apply(event)?;
        match event {
            Event::Started { run, time, tentative: t, .. } => {
                first.entry(*run).or_insert(*time);
                tentative += u32::from(*t);
            }
            Event::Raised { .. } => raised += 1,
            Event::Ended(e) => {
                capped += u32::from(e.cause == Cause::MemoryCap);
                relieved += u32::from(e.cause == Cause::NeedsRoom);
                lost += if matches!(e.cause, Cause::MemoryCap | Cause::NeedsRoom) { e.elapsed } else { 0.0 };
            }
            _ => {}
        }
    }
    Ok(Result { capped, relieved, tentative, raised, lost, ..measure(&state, &first) })
}

fn time_of(e: &Event) -> f64 {
    match e {
        Event::Submitted(s) => s.time,
        Event::Ended(e) => e.time,
        Event::Extended { time, .. }
        | Event::Started { time, .. }
        | Event::Raised { time, .. }
        | Event::Held { time, .. }
        | Event::Resumed { time, .. }
        | Event::Retried { time, .. }
        | Event::Promoted { time, .. }
        | Event::Updated { time, .. } => *time,
    }
}

/// Requests are handled in the order of `events`, which must be that of their times.
pub fn replay(events: &[Event], outside: &[(f64, f64)], config: &Config, total: f64) -> std::result::Result<Result, String> {
    let (needs, typical) = needs(events);
    let need = |key: (u64, u32)| {
        let duration = typical.get(&key.0).copied().unwrap_or(1.0);
        needs.get(&key).cloned().unwrap_or(Need { duration, memory: 0, cpu: duration, cause: Cause::Ok })
    };
    let kept = |e: &&Event| !matches!(e, Event::Started { .. } | Event::Raised { .. } | Event::Ended(_) | Event::Retried { .. });
    let mut requests = events.iter().filter(kept).peekable();
    let (mut state, mut scheduler, mut first) = (State::default(), Scheduler::default(), HashMap::new());
    // By run and item: the end, its cause, and the memory in use.
    let mut running: BTreeMap<(u64, u32), (f64, Cause, u64)> = BTreeMap::new();
    let (mut capped, mut relieved, mut tentative, mut raised, mut lost) = (0, 0, 0, 0, 0.0);
    let Some(mut now) = requests.peek().copied().map(time_of) else { return Ok(Result::default()) };
    loop {
        while let Some(event) = requests.next_if(|e| time_of(e) <= now) {
            state.apply(event)?;
            if let Event::Held { run, .. } = event {
                running.iter_mut().filter(|(k, _)| k.0 == *run).for_each(|(_, job)| (job.0, job.1) = (now, Cause::OnRequest));
            }
        }
        let at = outside.partition_point(|(t, _)| *t <= now);
        let others = at.checked_sub(1).map_or(OUTSIDE, |i| outside[i].1);
        let memory = |running: &BTreeMap<(u64, u32), (f64, Cause, u64)>| Measured {
            memory_available: (total - others - running.values().map(|j| j.2 as f64).sum::<f64>()).max(0.0) as u64,
            disk_free: u64::MAX,
            used: running.iter().map(|(k, j)| (*k, j.2)).collect(),
        };
        for victim in scheduler.retreat(&state, config, &memory(&running), &|_, _| false, now) {
            running.entry(victim).and_modify(|job| (job.0, job.1) = (now, Cause::NeedsRoom));
        }
        if let Some(victim) = scheduler.relieve(&state, config, &memory(&running), now) {
            running.entry(victim).and_modify(|job| (job.0, job.1) = (now, Cause::NeedsRoom));
        }
        // Who is at the cap gets a larger one if there is memory, and then goes on.
        let at_cap = |state: &State, (key, job): (&(u64, u32), &(f64, Cause, u64))| {
            let a = state.runs[&key.0].attempt(key.1)?;
            (job.0 <= now && job.2 == a.cap && need(*key).memory > a.cap && job.1 == Cause::MemoryCap).then_some(*key)
        };
        loop {
            let pressed: Vec<(u64, u32)> = running.iter().filter_map(|j| at_cap(&state, j)).collect();
            let raises = scheduler.raise(&state, config, &memory(&running), &pressed, now);
            if raises.is_empty() {
                break;
            }
            for r in raises {
                let (key, n) = ((r.run, r.item), need((r.run, r.item)));
                let a = state.runs[&r.run].attempt(r.item).ok_or("a job runs that did not start")?;
                let (attempt, end) = (a.number, a.started + n.duration);
                state.apply(&Event::Raised { run: r.run, item: r.item, attempt, time: now, cap: r.cap, lent: r.lent })?;
                raised += 1;
                running.insert(key, if n.memory > r.cap { (now, Cause::MemoryCap, r.cap) } else { (end.max(now), n.cause, n.memory) });
            }
        }
        let ended: Vec<(u64, u32)> = running.iter().filter(|(_, j)| j.0 <= now).map(|(k, _)| *k).collect();
        for key in ended {
            let Some((_, cause, used)) = running.remove(&key) else { continue };
            let run = &state.runs[&key.0];
            let attempt = run.attempt(key.1).ok_or("a job runs that did not start")?;
            let elapsed = now - attempt.started;
            // As in the service.
            let cause = if attempt.tentative && cause == Cause::MemoryCap { Cause::NeedsRoom } else { cause };
            capped += u32::from(cause == Cause::MemoryCap);
            relieved += u32::from(cause == Cause::NeedsRoom);
            lost += if matches!(cause, Cause::MemoryCap | Cause::NeedsRoom) { elapsed } else { 0.0 };
            let end = Ended {
                run: key.0,
                item: key.1,
                attempt: attempt.number,
                time: now,
                cause,
                code: None,
                signal: None,
                peak: used,
                elapsed,
                cpu: need(key).cpu,
                progress: false,
                most: config.most(&run.project),
                values: BTreeMap::new(),
            };
            state.apply(&Event::Ended(Box::new(end)))?;
        }
        let decision = scheduler.decide(&state, config, &memory(&running), now);
        for s in &decision.start {
            let attempt = state.runs[&s.run].entries[s.item as usize].attempts + 1;
            state.apply(&Event::Started { run: s.run, item: s.item, attempt, time: now, cap: s.cap, boot: String::new(), tentative: s.tentative })?;
            tentative += u32::from(s.tentative);
            first.entry(s.run).or_insert(now);
            let n = need((s.run, s.item));
            let job = if n.memory > s.cap { (now + REACHES_CAP * n.duration, Cause::MemoryCap, s.cap) } else { (now + n.duration, n.cause, n.memory) };
            running.insert((s.run, s.item), job);
        }
        let request = requests.peek().copied().map(time_of);
        let end = running.values().map(|j| j.0).min_by(f64::total_cmp);
        let round = (!decision.waiting.is_empty() && !running.is_empty()).then_some(now + ROUND);
        match [request, end, round].into_iter().flatten().min_by(f64::total_cmp) {
            Some(next) => now = next.max(now),
            None => break,
        }
    }
    Ok(Result { capped, relieved, tentative, raised, lost, ..measure(&state, &first) })
}

/// The same submissions, each up to `most` seconds later. One recorded day is one sample: small shifts can make a large
/// job just miss its turn, so that a single comparison says little.
fn shifted(events: &[Event], most: f64, random: &mut Random) -> Vec<Event> {
    let (mut later, mut latest) = (HashMap::new(), 0.0f64);
    let mut all = events.to_vec();
    for e in &mut all {
        if let Event::Submitted(s) = e {
            // The numbers of runs must stay in order.
            latest = latest.max(s.time + most * random.uniform());
            later.insert(s.run, latest - s.time);
            s.time = latest;
        }
    }
    // All else that belongs to a run moves with it, so that nothing comes before its submission.
    for e in &mut all {
        let by = later.get(&e.run()).copied().unwrap_or(0.0);
        match e {
            Event::Submitted(_) => {}
            Event::Ended(e) => e.time += by,
            Event::Extended { time, .. }
            | Event::Started { time, .. }
            | Event::Raised { time, .. }
            | Event::Held { time, .. }
            | Event::Resumed { time, .. }
            | Event::Retried { time, .. }
            | Event::Promoted { time, .. }
            | Event::Updated { time, .. } => *time += by,
        }
    }
    // Events of the same time keep their order.
    all.sort_by(|a, b| time_of(a).total_cmp(&time_of(b)));
    all
}

/// Shifted replays without something, called `what`, and with it, compared in pairs.
fn compare(what: &str, off: &Config, config: &Config, (events, outside): Recorded, total: f64, seeds: u64) -> std::result::Result<(), String> {
    let mean = |m: &BTreeMap<u64, f64>| m.values().sum::<f64>() / m.len().max(1) as f64;
    let most = |m: &BTreeMap<u64, f64>| m.values().copied().fold(0.0, f64::max);
    let mut rows: Vec<[[f64; 2]; 7]> = Vec::new();
    for seed in 1..=seeds {
        let events = shifted(events, SHIFT, &mut Random::new(seed));
        let (a, b) = (replay(&events, outside, off, total)?, replay(&events, outside, config, total)?);
        let of = |r: &Result| {
            let turnaround: Vec<f64> = r.turnaround.values().copied().collect();
            [mean(&r.wait), most(&r.wait), quantile(&turnaround, 0.5), mean(&r.turnaround), r.lost, f64::from(r.tentative), f64::from(r.raised)]
        };
        let (a, b) = (of(&a), of(&b));
        rows.push(std::array::from_fn(|i| [a[i], b[i]]));
    }
    println!("\n{seeds} replays, submissions shifted by up to {SHIFT} s. Medians, and in how many {what} gave less:\n");
    println!("{:<34}{:>10}{:>10}{:>12}", "", "without", "with", "less in");
    let names = ["mean wait for the first start, s", "longest wait, s", "median turnaround, s", "mean turnaround, s", "work lost, s", "tentative starts", "caps raised"];
    for (i, name) in names.iter().enumerate() {
        let side = |k: usize| quantile(&rows.iter().map(|r| r[i][k]).collect::<Vec<_>>(), 0.5);
        println!("{name:<34}{:>10.0}{:>10.0}{:>12}", side(0), side(1), rows.iter().filter(|r| r[i][1] < r[i][0]).count());
    }
    Ok(())
}

fn quantile(values: &[f64], q: f64) -> f64 {
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    v.get((v.len().max(1) - 1).min(((v.len().max(1) - 1) as f64 * q).round() as usize)).copied().unwrap_or(f64::NAN)
}

pub fn main(path: &Path, settings: &Settings, seeds: u64) -> std::result::Result<(), String> {
    let events = journal::read(path)?;
    let mut config = server::read_config()?;
    config.patience = settings.patience.unwrap_or(config.patience);
    config.tentative &= settings.tentative;
    config.raise_caps &= settings.raise_caps;
    let outside = outside(path);
    let total = batchli::computer::memory("MemTotal")? as f64;
    let (old, new) = (recorded(&events)?, replay(&events, &outside, &config, total)?);
    // Only runs that ended both times can be compared.
    let both: Vec<u64> = old.turnaround.keys().filter(|id| new.turnaround.contains_key(id)).copied().collect();
    let of = |m: &BTreeMap<u64, f64>| -> Vec<f64> { both.iter().filter_map(|id| m.get(id)).copied().collect() };
    println!(
        "Pool of {:.0} GiB and {} threads, on {:.0} GiB of memory; patience {} s, tentative starts {}, raised caps {}",
        config.pool_memory as f64 / (1u64 << 30) as f64,
        config.pool_cpus,
        total / (1u64 << 30) as f64,
        config.patience,
        if config.tentative { "on" } else { "off" },
        if config.raise_caps { "on" } else { "off" }
    );
    println!("{} experiments, {} measurements of the memory outside Batchli\n", both.len(), outside.len());
    println!("{:<32}{:>12}{:>12}", "", "recorded", "replayed");
    for (name, a, b) in [("turnaround", of(&old.turnaround), of(&new.turnaround)), ("wait for the first start", of(&old.wait), of(&new.wait))] {
        let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len().max(1) as f64;
        println!("{:<32}{:>12.0}{:>12.0}", format!("{name}, mean, s"), mean(&a), mean(&b));
        for (q, word) in [(0.5, "median"), (0.95, "95 %"), (1.0, "longest")] {
            println!("{:<32}{:>12.0}{:>12.0}", format!("{name}, {word}, s"), quantile(&a, q), quantile(&b, q));
        }
    }
    println!("{:<32}{:>12}{:>12}", "ended at the cap", old.capped, new.capped);
    println!("{:<32}{:>12}{:>12}", "ended to free memory", old.relieved, new.relieved);
    println!("{:<32}{:>12}{:>12}", "started tentatively", old.tentative, new.tentative);
    println!("{:<32}{:>12}{:>12}", "caps raised", old.raised, new.raised);
    println!("{:<32}{:>12.0}{:>12.0}", "work lost to both, s", old.lost, new.lost);
    let recorded: Recorded = (&events, &outside);
    if config.tentative {
        compare("tentative starts", &Config { tentative: false, ..config.clone() }, &config, recorded, total, seeds)?;
    }
    if config.raise_caps {
        compare("raised caps", &Config { raise_caps: false, ..config.clone() }, &config, recorded, total, seeds)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use batchli_core::arguments::Limits;
    use batchli_core::event::Submission;
    use batchli_core::items::Template;

    fn submitted(run: u64, time: f64, memory: Option<u64>) -> Event {
        Event::Submitted(Box::new(Submission {
            run,
            project: "/p".into(),
            name: format!("x{run}"),
            submitter: "human".into(),
            directory: "/".into(),
            template: Template::Arguments(vec![format!("./x{run}")]),
            stored: None,
            hash: None,
            items: vec![vec!["a".into()]],
            limits: Limits { cpus: 1, memory, ..Limits::default() },
            after: vec![],
            environment: vec![],
            secrets: vec![],
            time,
        }))
    }
    fn attempt(run: u64, start: f64, elapsed: f64, cap: u64, peak: u64) -> [Event; 2] {
        let end = Ended {
            run,
            item: 0,
            attempt: 1,
            time: start + elapsed,
            cause: Cause::Ok,
            code: None,
            signal: None,
            peak,
            elapsed,
            cpu: elapsed,
            progress: false,
            most: cap,
            values: BTreeMap::new(),
        };
        [Event::Started { run, item: 0, attempt: 1, time: start, cap, boot: "b".into(), tentative: false }, Event::Ended(Box::new(end))]
    }
    const G: u64 = 1 << 30;

    #[test]
    fn needless_waiting_disappears_and_durations_stay() {
        let mut events = vec![submitted(1, 0.0, Some(G)), submitted(2, 0.0, Some(G))];
        events.extend(attempt(1, 0.0, 100.0, G, 5));
        events.extend(attempt(2, 100.0, 50.0, G, 5));
        let config = Config::for_computer(100 * G, 8, 0);
        let old = recorded(&events).unwrap();
        assert_eq!((old.turnaround[&2], old.wait[&2]), (150.0, 100.0));
        let new = replay(&events, &[], &config, 1e11).unwrap();
        assert_eq!((new.turnaround[&1], new.turnaround[&2], new.wait[&2]), (100.0, 50.0, 0.0));
    }

    #[test]
    fn a_cap_that_is_too_small_costs_an_attempt() {
        let mut events = vec![submitted(1, 0.0, None)];
        events.extend(attempt(1, 0.0, 100.0, 8 * G, 6 * G));
        let config = Config { first_memory: 4 * G, ..Config::for_computer(100 * G, 8, 0) };
        let new = replay(&events, &[], &config, 1e11).unwrap();
        assert_eq!((new.capped, new.raised, new.turnaround[&1]), (0, 1, 100.0), "it gets more in time");
        let new = replay(&events, &[], &Config { raise_caps: false, ..config }, 1e11).unwrap();
        assert_eq!((new.capped, new.raised, new.turnaround[&1]), (1, 0, 150.0));
    }

    #[test]
    fn memory_outside_the_queue_delays_the_start() {
        let mut events = vec![submitted(1, 0.0, Some(20 * G)), submitted(2, 0.0, Some(G))];
        events.extend(attempt(1, 0.0, 100.0, 20 * G, 5));
        events.extend(attempt(2, 0.0, 500.0, G, 5));
        let config = Config::for_computer(100 * G, 8, 0);
        let outside = [(0.0, 75e9), (60.0, 0.0)];
        let new = replay(&events, &outside, &config, (100 * G) as f64).unwrap();
        assert_eq!(new.wait[&1], 60.0);
    }

    #[test]
    fn shifted_submissions_keep_their_order() {
        let events: Vec<Event> = (1..=50).map(|i| submitted(i, i as f64, None)).collect();
        let new = shifted(&events, 60.0, &mut Random::new(1));
        let times: Vec<f64> = new.iter().map(|e| if let Event::Submitted(s) = e { s.time } else { 0.0 }).collect();
        assert!(times.is_sorted() && times.iter().zip(1..).all(|(t, i)| *t >= f64::from(i) && *t < 111.0));
    }

    #[test]
    fn shifted_events_are_in_the_order_of_time_and_follow_their_submission() {
        let mut events = Vec::new();
        for i in 1..=50 {
            let t = i as f64;
            events.push(submitted(i, t, None));
            events.push(Event::Held { run: i, kill: false, by: "human".into(), reason: String::new(), time: t + 0.5 });
        }
        for seed in 1..=20 {
            let new = shifted(&events, 60.0, &mut Random::new(seed));
            assert!(new.iter().map(time_of).is_sorted());
            for run in 1..=50 {
                let own: Vec<&Event> = new.iter().filter(|e| e.run() == run).collect();
                assert!(matches!(own[..], [Event::Submitted(_), Event::Held { .. }]));
                assert!((time_of(own[1]) - time_of(own[0]) - 0.5).abs() < 1e-9);
            }
        }
    }

    #[test]
    fn an_empty_journal() {
        assert!(replay(&[], &[], &Config::for_computer(100 * G, 8, 0), 1e11).unwrap().turnaround.is_empty());
        assert!(quantile(&[], 0.5).is_nan());
    }
}
