//! `batchli statistics`: what the journal and the statistics say about how well Batchli works. It only reads files, so it
//! also works while the service is down.

use crate::{journal, log, statistics};
use batchli_core::event::Event;
use batchli_core::message::Message;
use batchli_core::outcome::Cause;
use batchli_core::state::{Run, State};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;
use std::path::Path;

/// Shorter jobs matter little to the scheduler, and there are many of them.
const LEAST_DURATION: f64 = 10.0;
/// How many names or mistakes are listed.
const LISTED: usize = 5;

pub fn of(root: &Path, days: f64) -> Result<String, String> {
    let now = crate::computer::now();
    let events = journal::read(&root.join("journal"))?;
    summarize(&events, &log::read(root, statistics::FILE), now - days * 86400.0, now)
}

fn quantile(values: &mut [f64], q: f64) -> f64 {
    values.sort_by(f64::total_cmp);
    values.get(((values.len().max(1) - 1) as f64 * q).round() as usize).copied().unwrap_or(f64::NAN)
}

fn percent(part: f64, all: f64) -> String {
    if all > 0.0 { format!("{:.1}%", 100.0 * part / all) } else { "none".into() }
}

fn number(m: &Message, key: &str) -> f64 {
    m.get(key).and_then(|v| v.parse().ok()).unwrap_or(0.0)
}

/// The largest entries first.
fn largest<K: Ord + Clone>(of: &BTreeMap<K, f64>) -> Vec<(K, f64)> {
    let mut all: Vec<(K, f64)> = of.iter().map(|(k, v)| (k.clone(), *v)).collect();
    all.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    all.truncate(LISTED);
    all
}

fn title(run: &Run) -> String {
    format!("{}/{}", run.project.rsplit('/').next().unwrap_or(""), run.name)
}

#[derive(Default)]
struct Jobs {
    ends: BTreeMap<String, f64>,
    /// Seconds of work that counted, and of attempts that did not, by cause.
    useful: f64,
    lost: BTreeMap<String, f64>,
    /// Logarithms of the duration divided by the predicted one, and how many were in the predicted range.
    errors: Vec<f64>,
    inside: usize,
    unpredicted: usize,
    /// Cap times duration, the part above the largest use, and that part for each experiment.
    granted: f64,
    unused: f64,
    unused_by: BTreeMap<String, f64>,
    /// Tentative attempts and their seconds: finished, and ended because others needed the memory.
    tentative: [(u32, f64); 2],
    /// Attempts that finished with more memory than their first cap, and those whose cap was raised in vain.
    raised: [(u32, f64); 2],
    /// Jobs that used more CPU time than they were granted.
    greedy: BTreeMap<String, f64>,
}

/// Replay the journal, so that every prediction is the one that today's code makes from what was known at that moment.
fn jobs(events: &[Event], since: f64) -> Result<(State, Jobs), String> {
    let (mut state, mut jobs) = (State::default(), Jobs::default());
    let mut predicted: HashMap<(u64, u32), Option<(f64, f64)>> = HashMap::new();
    for event in events {
        match event {
            Event::Started { run, item, .. } => {
                let range = state.runs.get(run).and_then(|r| state.estimate(r)).and_then(|e| e.duration());
                predicted.insert((*run, *item), range);
            }
            Event::Ended(e) => {
                let range = predicted.remove(&(e.run, e.item)).flatten();
                let run = state.runs.get(&e.run).ok_or("the journal ends a run that it does not know")?;
                let (cap, tentative) = run.attempt(e.item).map_or((0, false), |a| (a.granted(), a.tentative));
                let first = run.attempt(e.item).filter(|a| a.cap > a.first_cap).map(|a| a.first_cap);
                if e.time >= since {
                    *jobs.ends.entry(e.cause.to_string()).or_insert(0.0) += 1.0;
                    if e.cause == Cause::Ok {
                        jobs.useful += e.elapsed;
                    } else {
                        *jobs.lost.entry(e.cause.to_string()).or_insert(0.0) += e.elapsed;
                    }
                    if e.cause == Cause::Ok && e.elapsed >= LEAST_DURATION {
                        match range {
                            Some((low, high)) => {
                                jobs.errors.push((e.elapsed / (low * high).sqrt()).ln());
                                jobs.inside += usize::from((low..=high).contains(&e.elapsed));
                            }
                            None => jobs.unpredicted += 1,
                        }
                    }
                    if tentative && matches!(e.cause, Cause::Ok | Cause::NeedsRoom) {
                        let t = &mut jobs.tentative[usize::from(e.cause == Cause::NeedsRoom)];
                        *t = (t.0 + 1, t.1 + e.elapsed);
                    }
                    // Not counted: one that finished below its first cap, which would have been enough.
                    if first.is_some_and(|f| e.cause != Cause::Ok || e.peak > f) {
                        let r = &mut jobs.raised[usize::from(e.cause != Cause::Ok)];
                        *r = (r.0 + 1, r.1 + e.elapsed);
                    }
                    let unused = cap.saturating_sub(e.peak) as f64 * e.elapsed;
                    jobs.granted += cap as f64 * e.elapsed;
                    jobs.unused += unused;
                    *jobs.unused_by.entry(title(run)).or_insert(0.0) += unused;
                    let threads = e.cpu / e.elapsed.max(1e-3);
                    if e.elapsed >= LEAST_DURATION && threads > 1.2 * f64::from(run.limits.cpus) {
                        let most = jobs.greedy.entry(title(run)).or_insert(0.0);
                        *most = most.max(threads / f64::from(run.limits.cpus));
                    }
                }
            }
            _ => {}
        }
        state.apply(event)?;
    }
    Ok((state, jobs))
}

/// Times from submission to the first start, and to the last end of runs that ended by themselves.
fn times(events: &[Event], state: &State, since: f64) -> (Vec<f64>, Vec<f64>) {
    let mut first: HashMap<u64, f64> = HashMap::new();
    for event in events {
        if let Event::Started { run, time, .. } = event {
            first.entry(*run).or_insert(*time);
        }
    }
    let new = state.runs.values().filter(|r| r.submitted >= since && r.after.is_empty());
    let (mut waits, mut turnaround) = (Vec::new(), Vec::new());
    for run in new {
        waits.extend(first.get(&run.id).map(|t| t - run.submitted));
        if run.ended() && run.hold.is_none() {
            turnaround.push(run.latest() - run.submitted);
        }
    }
    (waits, turnaround)
}

pub fn summarize(events: &[Event], lines: &[(f64, Message)], since: f64, now: f64) -> Result<String, String> {
    let (state, mut jobs) = jobs(events, since)?;
    let mut out = String::new();
    let mut say = |key: &str, value: String| {
        let _ = writeln!(out, "{key}={value}");
    };
    let list = |all: Vec<(String, f64)>, show: &dyn Fn(f64) -> String| -> String {
        let words: Vec<String> = all.into_iter().map(|(k, v)| format!("{k}:{}", show(v))).collect();
        if words.is_empty() { "none".into() } else { words.join(" ") }
    };
    let quantiles = |mut v: Vec<f64>| -> String {
        if v.is_empty() {
            return "none".into();
        }
        let [a, b, c] = [0.5, 0.9, 1.0].map(|q| quantile(&mut v, q));
        format!("{a:.0} s median, {b:.0} s 90%, {c:.0} s longest")
    };

    // From the journal, so also for the time before there were statistics.
    let runs: Vec<&Run> = state.runs.values().filter(|r| r.submitted >= since).collect();
    let submitters: HashSet<&str> = runs.iter().map(|r| r.submitter.as_str()).collect();
    say("runs", format!("{} by {} submitters", runs.len(), submitters.len()));
    say("attempts_ended", list(largest(&jobs.ends), &|v| format!("{v:.0}")));
    let lost: f64 = jobs.lost.values().sum();
    say("work_lost", percent(lost, lost + jobs.useful));
    say("work_lost_by_cause", list(largest(&jobs.lost), &|v| format!("{v:.0}s")));
    let (waits, turnaround) = times(events, &state, since);
    say("wait_for_first_start", quantiles(waits));
    say("turnaround", quantiles(turnaround));
    say("memory_granted_but_never_used", percent(jobs.unused, jobs.granted));
    let unused = jobs.unused;
    say("unused_memory_by", list(largest(&jobs.unused_by), &|v| percent(v, unused)));
    let [done, gone] = jobs.tentative;
    say("tentative_jobs", format!("{} finished ({:.0} s), {} ended for others ({:.0} s lost)", done.0, done.1, gone.0, gone.1));
    let [saved, vain] = jobs.raised;
    say("raised_caps", format!("{} finished ({:.0} s of work kept), {} ended all the same ({:.0} s lost)", saved.0, saved.1, vain.0, vain.1));
    let n = jobs.errors.len();
    say("durations_predicted", format!("{n} of {} jobs of at least {LEAST_DURATION} s", n + jobs.unpredicted));
    if n > 0 {
        say("durations_in_the_80%_range", percent(jobs.inside as f64, n as f64));
        // Between the mean and the maximum, so that rare large errors count more.
        let pooled = (jobs.errors.iter().map(|e| e.abs().powi(3)).sum::<f64>() / n as f64).cbrt();
        let middle = quantile(&mut jobs.errors, 0.5);
        say("duration_error_factor", format!("{:.2} (3-norm), bias {:.2} (median)", pooled.exp(), middle.exp()));
    }
    say("threads_used_per_granted", list(largest(&jobs.greedy), &|v| format!("{v:.1}")));

    // From the statistics.
    let of = |verb: &'static str| lines.iter().filter(move |(t, m)| *t >= since && m.verb == verb).map(|(_, m)| m);
    let computer: Vec<&Message> = of("computer").collect();
    let covered: f64 = computer.iter().map(|m| number(m, "seconds")).sum();
    let from = events.first().map_or(now, |e| match e {
        Event::Submitted(s) => s.time.max(since),
        _ => since,
    });
    say("time_with_statistics", percent(covered.max(0.0), now - from));
    if covered > 0.0 {
        let (mut reasons, mut requests) = (BTreeMap::new(), BTreeMap::new());
        // Time in which something waited for its turn, and what the pool did in that time.
        let (mut queued, mut memory, mut cpus, mut busy) = (0.0, 0.0, 0.0, 0.0);
        let mut pool = (0.0, 0.0);
        for (time, m) in lines {
            if m.verb == "settings" {
                pool = (number(m, "pool_memory"), number(m, "pool_cpus"));
            }
            if m.verb != "computer" || *time < since {
                continue;
            }
            let mut waits = false;
            for wait in m.all("wait") {
                let words: Vec<&str> = wait.split(' ').collect();
                if let [_, reason, seconds] = words[..] {
                    *reasons.entry(reason.to_string()).or_insert(0.0) += seconds.parse::<f64>().unwrap_or(0.0);
                    waits |= !["after", "own_limit"].contains(&reason);
                }
            }
            for (verb, count) in m.all("requests").filter_map(|r| r.split_once(' ')) {
                *requests.entry(verb.to_string()).or_insert(0.0) += count.parse::<f64>().unwrap_or(0.0);
            }
            if waits && pool.0 > 0.0 && pool.1 > 0.0 {
                let seconds = number(m, "seconds");
                queued += seconds;
                memory += seconds * number(m, "memory_granted") / pool.0;
                cpus += seconds * number(m, "cpus_granted") / pool.1;
                busy += seconds * number(m, "cpus_used") / pool.1;
            }
        }
        let all: f64 = reasons.values().sum();
        say("waited_for", list(largest(&reasons), &|v| percent(v, all)));
        say("time_with_a_queue", percent(queued, covered));
        if queued > 0.0 {
            let [m, c, b] = [memory, cpus, busy].map(|x| percent(x, queued));
            say("pool_while_queued", format!("memory granted {m}, threads granted {c}, threads busy {b}"));
        }
        let of_ai = |key: &str| computer.iter().map(|m| number(m, key) * number(m, "seconds")).sum::<f64>();
        let ai_busy: f64 = computer.iter().map(|m| number(m, "ai_busy")).sum();
        if ai_busy > 0.0 {
            let (running, waiting) = (of_ai("ai_running") / ai_busy, of_ai("ai_waiting") / ai_busy);
            say("ai_model_busy", format!("{}, then with {running:.1} queries and {waiting:.1} waiting", percent(ai_busy, covered)));
        }
        for key in ["pressure_cpu", "pressure_memory", "pressure_io"] {
            let stalled: f64 = computer.iter().map(|m| number(m, key) * number(m, "seconds")).sum();
            say(key, percent(stalled, covered));
        }
        let least = computer.iter().map(|m| number(m, "memory_available_least")).fold(f64::INFINITY, f64::min);
        say("memory_available_least", format!("{:.1} GiB", least / 2f64.powi(30)));
        say("requests", list(largest(&requests), &|v| format!("{v:.0}")));
    }
    let flat: Vec<f64> = of("job").map(|m| number(m, "mean_memory") / number(m, "peak_memory").max(1.0)).collect();
    if !flat.is_empty() {
        say("mean_memory_of_peak", format!("{} over {} jobs", percent(flat.iter().sum(), flat.len() as f64), flat.len()));
    }
    let mut mistakes: BTreeMap<String, f64> = BTreeMap::new();
    of("mistake").for_each(|m| *mistakes.entry(m.get("problem").unwrap_or("").to_string()).or_insert(0.0) += 1.0);
    for (problem, count) in largest(&mistakes) {
        say("mistake", format!("{count:.0} times: {}", batchli_core::message::printable(&problem, false)));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use batchli_core::arguments::Limits;
    use batchli_core::event::{Ended, Submission};
    use batchli_core::items::Template;

    fn submitted(run: u64, time: f64, items: usize) -> Event {
        Event::Submitted(Box::new(Submission {
            run,
            project: "/home/YOU/my-project".into(),
            name: format!("sweep{run}"),
            submitter: "human".into(),
            directory: "/".into(),
            template: Template::Arguments(vec!["./sweep".into()]),
            stored: None,
            hash: None,
            items: (0..items).map(|i| vec![i.to_string()]).collect(),
            limits: Limits { cpus: 1, ..Limits::default() },
            after: vec![],
            environment: vec![],
            secrets: vec![],
            time,
        }))
    }
    /// One attempt with a cap of 1000 bytes.
    fn attempt(run: u64, item: u32, start: f64, elapsed: f64, cause: Cause, cpu: f64) -> [Event; 2] {
        let end = Ended {
            run,
            item,
            attempt: 1,
            time: start + elapsed,
            cause,
            code: None,
            signal: None,
            peak: 250,
            elapsed,
            cpu,
            progress: false,
            most: 1000,
            values: BTreeMap::new(),
        };
        [Event::Started { run, item, attempt: 1, time: start, cap: 1000, boot: "b".into(), tentative: false }, Event::Ended(Box::new(end))]
    }
    fn has(text: &str, line: &str) {
        assert!(text.lines().any(|l| l == line), "{line:?} is not in:\n{text}");
    }

    #[test]
    fn a_small_history() {
        let mut events = vec![submitted(1, 0.0, 3)];
        events.extend(attempt(1, 0, 5.0, 100.0, Cause::Ok, 90.0));
        events.extend(attempt(1, 1, 105.0, 100.0, Cause::Ok, 400.0));
        events.extend(attempt(1, 2, 205.0, 50.0, Cause::OnRequest, 0.0));
        let line = |m: Message| (100.0, m);
        let computer = Message::new("computer").with("seconds", 60).with("memory_granted", 500).with("cpus_granted", 2);
        let computer = computer.with("cpus_used", 1).with("pressure_io", 0.5).with("memory_available_least", 1u64 << 30);
        let lines = [
            line(Message::new("settings").with("pool_memory", 1000).with("pool_cpus", 4)),
            line(computer.with("wait", "1 cpus 45").with("wait", "2 own_limit 15").with("requests", "status 3")),
            line(Message::new("job").with("mean_memory", 50).with("peak_memory", 100)),
            line(Message::new("mistake").with("problem", "a\u{1b}b")),
        ];
        let text = summarize(&events, &lines, 0.0, 600.0).unwrap();
        for expected in [
            "runs=1 by 1 submitters",
            "attempts_ended=ok:2 on_request:1",
            "work_lost=20.0%",
            "wait_for_first_start=5 s median, 5 s 90%, 5 s longest",
            "memory_granted_but_never_used=75.0%",
            "durations_predicted=1 of 2 jobs of at least 10 s",
            "durations_in_the_80%_range=100.0%",
            "tentative_jobs=0 finished (0 s), 0 ended for others (0 s lost)",
            "raised_caps=0 finished (0 s of work kept), 0 ended all the same (0 s lost)",
            "threads_used_per_granted=my-project/sweep1:4.0",
            "time_with_statistics=10.0%",
            "waited_for=cpus:75.0% own_limit:25.0%",
            "pool_while_queued=memory granted 50.0%, threads granted 50.0%, threads busy 25.0%",
            "pressure_io=50.0%",
            "memory_available_least=1.0 GiB",
            "requests=status:3",
            "mean_memory_of_peak=50.0% over 1 jobs",
            "mistake=1 times: a\\x1bb",
        ] {
            has(&text, expected);
        }
    }

    #[test]
    fn raised_caps_count_when_they_were_needed() {
        let mut events = vec![submitted(1, 0.0, 3)];
        // The peak is 250: above the first cap in the first two.
        for (item, first, cause) in [(0, 200, Cause::Ok), (1, 200, Cause::NeedsRoom), (2, 260, Cause::Ok)] {
            let [mut start, end] = attempt(1, item, 5.0, 100.0, cause, 1.0);
            if let Event::Started { cap, .. } = &mut start {
                *cap = first;
            }
            events.extend([start, Event::Raised { run: 1, item, attempt: 1, time: 50.0, cap: 400, lent: 200 }, end]);
        }
        let text = summarize(&events, &[], 0.0, 600.0).unwrap();
        has(&text, "raised_caps=1 finished (100 s of work kept), 1 ended all the same (100 s lost)");
    }

    #[test]
    fn nothing_yet_and_nothing_recent() {
        has(&summarize(&[], &[], 0.0, 10.0).unwrap(), "runs=0 by 0 submitters");
        let mut events = vec![submitted(1, 0.0, 1)];
        events.extend(attempt(1, 0, 5.0, 100.0, Cause::Ok, 1.0));
        let text = summarize(&events, &[], 1000.0, 2000.0).unwrap();
        has(&text, "attempts_ended=none");
        assert!(!text.contains("NaN"), "{text}");
    }
}
