//! Short reports for agents and people. The last line, `next=`, is always a safe next step.

use crate::message::Message;
use crate::outcome::{push_end, signal_name, Cause};
use crate::report::is_number;
use crate::schedule::Reason;
use crate::state::{Run, State, Status};
use std::collections::BTreeMap;

/// At most this many result keys are summarized.
const KEYS: usize = 12;

fn number(x: f64) -> String {
    // Six significant digits, without superfluous zeros.
    if x == 0.0 || !x.is_finite() {
        return "0".into();
    }
    let digits = (5 - x.abs().log10().floor() as i32).clamp(0, 12) as usize;
    let text = format!("{x:.digits$}");
    if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.').to_string() } else { text }
}

fn values_of(run: &Run) -> BTreeMap<&str, Vec<f64>> {
    let mut out: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
    for entry in run.entries.iter().filter(|e| e.status == Status::Done) {
        for (k, v) in &entry.values {
            if let (true, Ok(x)) = (is_number(v), v.parse()) {
                out.entry(k).or_default().push(x);
            }
        }
    }
    out
}

fn mean(values: &[f64]) -> f64 {
    values.iter().sum::<f64>() / values.len().max(1) as f64
}

/// What is known about one run: counts, failures by cause, results, and a comparison with the previous version.
pub fn results(state: &State, run: &Run, waiting: Option<Reason>, now: f64) -> Message {
    let mut m = Message::new("results").with("name", &run.name).with("generation", run.generation);
    m.push("state", run.state_name());
    if run.has_items {
        m.push("done", run.done);
        m.push("total", run.entries.len());
        m.push("running", run.running().len());
        m.push("waiting", run.waiting());
        m.push("failed", run.failed);
    }
    if let Some(hold) = &run.hold {
        // After a kill, the state itself tells by whom.
        if !(hold.kill && run.ended()) {
            m.push(if hold.kill { "kill_requested_by" } else { "stopped_by" }, &hold.by);
        }
        if !hold.reason.is_empty() {
            m.push("reason", &hold.reason);
        }
    }
    if let Some(reason) = waiting.filter(|_| run.running().len() == 0 && !run.ended()) {
        m.push("waiting_for", waiting_text(state, run, reason));
    }
    // One example for each cause of failure.
    let mut causes: BTreeMap<Cause, (u32, String)> = BTreeMap::new();
    for entry in &run.entries {
        if let Status::Failed(cause) = entry.status {
            let example = causes.entry(cause).or_insert_with(|| (0, entry.item.text()));
            example.0 += 1;
        }
    }
    for (cause, (count, example)) in &causes {
        m.push(&format!("failed_{cause}"), count);
        if run.has_items {
            m.push(&format!("failed_{cause}_example"), example);
        }
    }
    let killed = run.entries.iter().filter(|e| e.cap.is_some() && !matches!(e.status, Status::Failed(_))).count();
    if killed > 0 {
        m.push("retried_with_more_memory", killed);
    }
    let versions: std::collections::BTreeSet<_> =
        run.entries.iter().filter(|e| e.status == Status::Done).filter_map(|e| e.last.as_ref()?.hash.as_deref()).collect();
    if versions.len() > 1 {
        m.push("program_versions_mixed", versions.len());
    }
    if run.has_items {
        for (key, values) in values_of(run).iter().take(KEYS) {
            m.push(&format!("{key}_mean"), number(mean(values)));
            m.push(&format!("{key}_min"), number(values.iter().copied().fold(f64::INFINITY, f64::min)));
            m.push(&format!("{key}_max"), number(values.iter().copied().fold(f64::NEG_INFINITY, f64::max)));
        }
    } else if let Some(entry) = run.entries.first() {
        for (k, v) in &entry.values {
            m.push(k, v);
        }
        if let Some(last) = &entry.last {
            push_end(&mut m, last.code, last.signal);
        }
    }
    if let Some(old) = state.previous(run).filter(|_| run.has_items) {
        compare(&mut m, run, old);
    }
    if let Some((low, high)) = time_left(state, run, now) {
        m.push("time_left_low", number(low));
        m.push("time_left_high", number(high));
    }
    m.push("next", next_step(run));
    m
}

/// Only items that both versions finished are compared.
fn compare(m: &mut Message, run: &Run, old: &Run) {
    let before: BTreeMap<&str, _> =
        old.entries.iter().filter(|e| e.status == Status::Done).map(|e| (e.item.key.as_str(), &e.values)).collect();
    let mut shared = 0;
    let mut keys: BTreeMap<&str, (u32, u32, u32, f64, f64)> = BTreeMap::new();
    for entry in run.entries.iter().filter(|e| e.status == Status::Done) {
        let Some(old_values) = before.get(entry.item.key.as_str()) else { continue };
        shared += 1;
        for (k, v) in &entry.values {
            let old_value = old_values.get(k).filter(|o| is_number(o)).and_then(|o| o.parse::<f64>().ok());
            let (Some(b), true, Ok(a)) = (old_value, is_number(v), v.parse::<f64>()) else { continue };
            let sum = keys.entry(k).or_default();
            match a.total_cmp(&b) {
                std::cmp::Ordering::Greater => sum.0 += 1,
                std::cmp::Ordering::Less => sum.1 += 1,
                std::cmp::Ordering::Equal => sum.2 += 1,
            }
            sum.3 += a;
            sum.4 += b;
        }
    }
    m.push("compared_with_generation", old.generation);
    m.push("shared", shared);
    for (key, (higher, lower, equal, new, old)) in keys.iter().take(KEYS) {
        let n = f64::from(higher + lower + equal);
        m.push(&format!("{key}_higher"), higher);
        m.push(&format!("{key}_lower"), lower);
        m.push(&format!("{key}_equal"), equal);
        m.push(&format!("{key}_shared_mean"), number(new / n));
        m.push(&format!("{key}_shared_mean_before"), number(old / n));
    }
}

/// A rough range for the remaining time, while something runs.
fn time_left(state: &State, run: &Run, now: f64) -> Option<(f64, f64)> {
    let width = run.running().len();
    if width == 0 || run.hold.is_some() {
        return None;
    }
    let (low, high) = state.estimate(run)?.duration()?;
    let spent: f64 = run.running().filter_map(|i| run.attempt(i)).map(|a| (now - a.started).max(0.0)).sum();
    let jobs = (run.waiting() + width) as f64;
    let left = |each: f64| ((jobs * each - spent) / width as f64).max(0.0);
    Some((left(low), left(high)))
}

fn waiting_text(state: &State, run: &Run, reason: Reason) -> String {
    match (reason, state.blocker(run)) {
        (Reason::After, Some(b)) if b.hold.is_some() => format!("{}, which was {}", b.name, b.state_name()),
        (Reason::After, Some(b)) => b.name.clone(),
        _ => reason.text().into(),
    }
}

fn next_step(run: &Run) -> String {
    let name = &run.name;
    match &run.hold {
        Some(hold) if hold.by == "human" => return "A human ended this. Do not submit it again; ask".into(),
        Some(hold) if hold.kill => return "batchli status".into(),
        Some(_) => return format!("batchli resume {name}, to continue"),
        None => {}
    }
    if !run.ended() {
        return format!("batchli wait {name} --timeout 9m");
    }
    if run.failed == 0 {
        return if run.has_items { format!("batchli results {name}") } else { format!("batchli logs {name}") };
    }
    let example = run.entries.iter().find(|e| matches!(e.status, Status::Failed(_)));
    match example {
        Some(e) if run.has_items => {
            format!("batchli logs {name} {}, then batchli retry {name} --failed", crate::items::quote(&e.item.text()))
        }
        _ => format!("batchli logs {name}"),
    }
}

/// One line for each run that has not ended.
pub fn status(state: &State, waiting: &BTreeMap<u64, Reason>, now: f64) -> Message {
    let mut m = Message::new("status");
    for run in state.active() {
        let mut line = format!("{} project={} state={}", run.name, run.project, run.state_name());
        if run.has_items {
            line += &format!(" done={}/{} running={}", run.done, run.entries.len(), run.running().len());
            if run.failed > 0 {
                line += &format!(" failed={}", run.failed);
            }
        }
        if let Some((low, high)) = time_left(state, run, now) {
            line += &format!(" time_left={}..{}", number(low), number(high));
        }
        if let (Some(reason), 0) = (waiting.get(&run.id), run.running().len()) {
            line += &format!(" waiting_for={}", waiting_text(state, run, *reason).replace(' ', "_"));
        }
        line += &format!(" by={}", run.submitter);
        m.push("run", line);
    }
    // A name belongs to its project, and this list shows all projects.
    let next = match state.active().next() {
        Some(run) => format!("cd {} && batchli results {}", crate::items::quote(&run.project), run.name),
        None => "nothing waits or runs".into(),
    };
    m.push("next", next);
    m
}

/// All results as a table: one line per item, with tabs between columns.
pub fn table(run: &Run) -> String {
    let own = ["batchli_state", "batchli_cause", "batchli_attempts", "batchli_exit", "batchli_signal", "batchli_elapsed", "batchli_cpu", "batchli_peak_memory", "batchli_program"];
    let keys: std::collections::BTreeSet<&str> = run.entries.iter().flat_map(|e| e.values.keys().map(String::as_str)).collect();
    let clean = |s: &str| crate::message::escape(s);
    let mut out = String::from("item");
    for k in keys.iter().copied().chain(own) {
        out += "\t";
        out += k;
    }
    out += "\n";
    for e in &run.entries {
        out += &clean(&e.item.text());
        for k in &keys {
            out += "\t";
            out += &clean(e.values.get(*k).map_or("", String::as_str));
        }
        let state = match e.status {
            Status::Waiting => "waiting",
            Status::Running(_) => "running",
            Status::Done => "done",
            Status::Failed(_) => "failed",
        };
        let last = e.last.as_ref();
        let show = |v: Option<String>| v.unwrap_or_default();
        for v in [
            state.to_string(),
            show(last.map(|l| l.cause.to_string())),
            e.attempts.to_string(),
            show(last.filter(|l| l.signal.is_none()).and_then(|l| l.code).map(|c| c.to_string())),
            show(last.and_then(|l| l.signal).map(signal_name)),
            show(last.map(|l| number(l.elapsed))),
            show(last.map(|l| number(l.cpu))),
            show(last.map(|l| l.peak.to_string())),
            show(last.and_then(|l| l.hash.clone())),
        ] {
            out += "\t";
            out += &v;
        }
        out += "\n";
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{Event, Submission};
    use crate::state::testing::*;

    fn finished(s: &mut State, items: usize, value: impl Fn(u32) -> String) -> u64 {
        let sub = submission(s, "/p", "x", items);
        let id = submit(s, sub);
        for i in 0..items as u32 {
            start(s, id, i, G);
            end_with(s, id, i, "score", &value(i));
        }
        id
    }
    fn of(s: &State, id: u64) -> Message {
        results(s, &s.runs[&id], None, 3000.0)
    }

    #[test]
    fn numbers_are_short() {
        for (x, text) in [(0.0, "0"), (0.5, "0.5"), (1.0 / 3.0, "0.333333"), (1234567.0, "1234567"), (-2.0, "-2"), (100.0, "100"), (1e-7, "0.0000001"), (f64::NAN, "0")] {
            assert_eq!(number(x), text);
        }
    }

    #[test]
    fn counts_and_summary() {
        let mut s = State::default();
        let id = finished(&mut s, 3, |i| i.to_string());
        let m = of(&s, id);
        for (k, v) in [("state", "done"), ("done", "3"), ("total", "3"), ("score_mean", "1"), ("score_min", "0"), ("score_max", "2")] {
            assert_eq!(m.get(k), Some(v), "{k}");
        }
        assert_eq!(m.fields.last().unwrap().0, "next");
        assert_eq!(m.get("time_left_low"), None);
    }

    #[test]
    fn values_that_are_not_numbers_are_left_out_of_the_summary() {
        let mut s = State::default();
        let id = finished(&mut s, 2, |i| if i == 0 { "NaN".into() } else { "4".into() });
        assert_eq!(of(&s, id).get("score_mean"), Some("4"));
    }

    #[test]
    fn versions_are_compared_on_shared_items_only() {
        let mut s = State::default();
        finished(&mut s, 3, |_| "1".into());
        let sub = submission(&s, "/p", "x", 5);
        let id = submit(&mut s, sub);
        for (i, v) in [(0, "2"), (1, "0"), (2, "1"), (4, "100")] {
            start(&mut s, id, i, G);
            end_with(&mut s, id, i, "score", v);
        }
        let m = of(&s, id);
        for (k, v) in [
            ("compared_with_generation", "1"),
            ("shared", "3"),
            ("score_higher", "1"),
            ("score_lower", "1"),
            ("score_equal", "1"),
            ("score_shared_mean", "1"),
            ("score_shared_mean_before", "1"),
        ] {
            assert_eq!(m.get(k), Some(v), "{k}");
        }
    }

    #[test]
    fn failures_are_grouped_with_one_example() {
        let mut s = State::default();
        let sub = submission(&s, "/p", "x", 3);
        let id = submit(&mut s, sub);
        for (i, cause) in [Cause::Error, Cause::Error, Cause::Timeout].into_iter().enumerate() {
            start(&mut s, id, i as u32, G);
            end(&mut s, id, i as u32, cause);
        }
        let m = of(&s, id);
        assert_eq!((m.get("failed_error"), m.get("failed_error_example"), m.get("failed_timeout")), (Some("2"), Some("0"), Some("1")));
        assert_eq!(m.get("next"), Some("batchli logs x 0, then batchli retry x --failed"));
    }

    #[test]
    fn the_next_step_fits_the_state() {
        let mut s = State::default();
        let sub = submission(&s, "/p", "x", 1);
        let id = submit(&mut s, sub);
        assert_eq!(of(&s, id).get("next"), Some("batchli wait x --timeout 9m"));
        let held = |by: &str, kill| Event::Held { run: id, kill, by: by.into(), reason: "worse".into(), time: 1.0 };
        s.apply(&held("agent:1", false)).unwrap();
        assert!(of(&s, id).get("next").unwrap().contains("resume"));
        assert_eq!(of(&s, id).get("reason"), Some("worse"));
        s.apply(&held("human", true)).unwrap();
        let m = of(&s, id);
        assert_eq!((m.get("state"), m.get("killed_by")), (Some("killed with batchli kill by human"), None));
        assert!(m.get("next").unwrap().contains("Do not submit it again"));
        assert!(!m.get("next").unwrap().contains("--force"));
    }

    #[test]
    fn waiting_is_explained() {
        let mut s = State::default();
        let sub = submission(&s, "/p", "first", 1);
        let a = submit(&mut s, sub);
        let sub = Submission { after: vec![a], ..submission(&s, "/p", "second", 1) };
        let b = submit(&mut s, sub);
        let m = results(&s, &s.runs[&b], Some(Reason::After), 0.0);
        assert_eq!(m.get("waiting_for"), Some("first"));
        let m = results(&s, &s.runs[&a], Some(Reason::Memory), 0.0);
        assert_eq!(m.get("waiting_for"), Some("memory"));
        s.apply(&Event::Held { run: a, kill: true, by: "agent:1".into(), reason: String::new(), time: 1.0 }).unwrap();
        let m = results(&s, &s.runs[&b], Some(Reason::After), 0.0);
        assert_eq!(m.get("waiting_for"), Some("first, which was killed with batchli kill by agent:1"));
    }

    #[test]
    fn a_single_command_shows_its_values_and_exit_code() {
        let mut s = State::default();
        let sub = Submission { items: vec![], ..submission(&s, "/p", "x", 0) };
        let id = submit(&mut s, sub);
        start(&mut s, id, 0, G);
        let mut e = ended(&s, id, 0, Cause::Ok);
        e.code = Some(0);
        e.values.insert("loss".into(), "0.2".into());
        s.apply(&Event::Ended(Box::new(e))).unwrap();
        let m = of(&s, id);
        assert_eq!((m.get("loss"), m.get("exit"), m.get("total")), (Some("0.2"), Some("0"), None));
    }

    #[test]
    fn mixed_versions_are_told() {
        let mut s = State::default();
        let sub = submission(&s, "/p", "x", 2);
        let id = submit(&mut s, sub);
        start(&mut s, id, 0, G);
        end(&mut s, id, 0, Cause::Ok);
        s.apply(&Event::Updated { run: id, by: "agent:1".into(), program: "./g".into(), stored: None, hash: Some("v2".into()), time: 1.0 }).unwrap();
        start(&mut s, id, 1, G);
        end(&mut s, id, 1, Cause::Ok);
        assert_eq!(of(&s, id).get("program_versions_mixed"), Some("2"));
    }

    #[test]
    fn the_time_left_is_a_range_while_it_runs() {
        let mut s = State::default();
        let sub = submission(&s, "/p", "x", 12);
        let id = submit(&mut s, sub);
        for i in 0..2 {
            start(&mut s, id, i, G);
            end(&mut s, id, i, Cause::Ok);
        }
        start(&mut s, id, 2, G);
        let m = results(&s, &s.runs[&id], None, 2000.0);
        let get = |k| m.get(k).unwrap().parse::<f64>().unwrap();
        assert!(get("time_left_low") < 100.0 && get("time_left_high") > 100.0, "ten items of about 10 s, one at a time");
    }

    #[test]
    fn status_lists_what_waits_and_runs() {
        let mut s = State::default();
        assert_eq!(status(&s, &BTreeMap::new(), 0.0).fields.len(), 1);
        finished(&mut s, 1, |_| "1".into());
        let sub = submission(&s, "/p", "y", 4);
        let id = submit(&mut s, sub);
        let m = status(&s, &BTreeMap::from([(id, Reason::Cpus)]), 0.0);
        let lines: Vec<_> = m.all("run").collect();
        assert_eq!(lines.len(), 1, "finished runs are not listed");
        assert!(lines[0].starts_with("y project=/p state=waiting done=0/4 running=0") && lines[0].contains("waiting_for=cpus"));
        assert_eq!(m.get("next"), Some("cd /p && batchli results y"));
    }

    #[test]
    fn the_table_has_a_row_for_every_item() {
        let mut s = State::default();
        let items = vec![vec!["a\tb".to_string()], vec!["c".into()]];
        let sub = Submission { items, ..submission(&s, "/p", "x", 0) };
        let id = submit(&mut s, sub);
        start(&mut s, id, 0, G);
        end_with(&mut s, id, 0, "score", "0.5");
        let text = table(&s.runs[&id]);
        let rows: Vec<Vec<&str>> = text.lines().map(|l| l.split('\t').collect()).collect();
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|r| r.len() == rows[0].len()));
        assert_eq!(rows[1][..4], ["a\\tb", "0.5", "done", "ok"]);
        assert_eq!(rows[2][..3], ["c", "", "waiting"]);
    }
}
