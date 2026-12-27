//! What the page shows, computed from the events of the journal.

use crate::json::Json;
use batchli_core::event::Event;
use batchli_core::items::quote;
use batchli_core::message::Message;
use batchli_core::outcome::signal_name;
use batchli_core::state::{Run, State, Status};
use std::collections::HashMap;

/// Ended runs in one picture. All unfinished runs are always shown.
const ENDED_RUNS: usize = 100;

/// One attempt: how long it held which part of the computer.
struct Span {
    project: usize,
    start: f64,
    end: Option<f64>,
    memory: f64,
    cpus: f64,
}

#[derive(Default)]
pub struct View {
    state: State,
    spans: Vec<Span>,
    /// The span of each attempt that has not ended.
    open: HashMap<(u64, u32), usize>,
    /// In the order of their first submission, so that a project keeps its colour.
    projects: Vec<String>,
}

fn state_text(status: &Status) -> &'static str {
    match status {
        Status::Waiting => "waiting",
        Status::Running(_) => "running",
        Status::Done => "done",
        Status::Failed(_) => "failed",
    }
}

impl View {
    /// Add complete lines of the journal, without variables of environments.
    pub fn add(&mut self, text: &str) -> Result<(), String> {
        for line in text.lines() {
            let (_, line) = line.split_once('\t').ok_or("a line without its hash")?;
            self.apply(&Event::decode(&Message::decode_line(line)?)?)?;
        }
        Ok(())
    }

    fn apply(&mut self, event: &Event) -> Result<(), String> {
        self.state.apply(event)?;
        match event {
            Event::Submitted(s) if !self.projects.contains(&s.project) => self.projects.push(s.project.clone()),
            Event::Started { run, item, time, cap, tentative, .. } => {
                let r = &self.state.runs[run];
                let project = self.projects.iter().position(|p| *p == r.project).unwrap_or(0);
                self.open.insert((*run, *item), self.spans.len());
                let cpus = f64::from(r.limits.cpus);
                // A tentative job uses what was granted to others.
                let memory = if *tentative { 0.0 } else { *cap as f64 };
                self.spans.push(Span { project, start: *time, end: None, memory, cpus });
            }
            Event::Raised { run, item, time, .. } => {
                let granted = self.state.runs[run].attempt(*item).map_or(0, |a| a.granted()) as f64;
                if let Some(i) = self.open.get_mut(&(*run, *item)) {
                    let Span { project, memory, cpus, .. } = self.spans[*i];
                    if granted != memory {
                        self.spans[*i].end = Some(*time);
                        *i = self.spans.len();
                        self.spans.push(Span { project, start: *time, end: None, memory: granted, cpus });
                    }
                }
            }
            Event::Ended(e) => {
                if let Some(i) = self.open.remove(&(e.run, e.item)) {
                    self.spans[i].end = Some(e.time);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// For each project, the mean of what it held in each of `bins` equal parts of the time from `from` to `to`.
    fn held(&self, from: f64, to: f64, bins: usize, what: impl Fn(&Span) -> f64) -> Vec<Vec<f64>> {
        let mut all = vec![vec![0.0; bins]; self.projects.len()];
        let width = (to - from) / bins as f64;
        for span in &self.spans {
            let (start, end) = (span.start.max(from), span.end.unwrap_or(to).min(to));
            if end <= start {
                continue;
            }
            let first = ((start - from) / width) as usize;
            for (i, bin) in all[span.project].iter_mut().enumerate().skip(first) {
                let left = from + i as f64 * width;
                if left >= end {
                    break;
                }
                *bin += what(span) * ((end.min(left + width) - start.max(left)) / width).max(0.0);
            }
        }
        all
    }

    /// Everything but the items of the runs.
    pub fn picture(&self, now: f64, window: f64, bins: usize) -> String {
        let mut j = Json::default();
        j.open('{');
        j.key("projects");
        j.open('[');
        self.projects.iter().for_each(|p| j.text(p));
        j.close(']');
        for (key, all) in [
            ("memory", self.held(now - window, now, bins, |s| s.memory)),
            ("cpus", self.held(now - window, now, bins, |s| s.cpus)),
        ] {
            j.key(key);
            j.open('[');
            for project in all {
                j.open('[');
                project.into_iter().for_each(|v| j.number(v));
                j.close(']');
            }
            j.close(']');
        }
        // The reply `status` of the service has the unfinished runs in this order too.
        j.key("runs");
        j.open('[');
        self.state.active().for_each(|r| self.push_run(&mut j, r));
        let mut ended: Vec<&Run> = self.state.runs.values().filter(|r| r.ended()).collect();
        ended.sort_by(|a, b| b.latest().total_cmp(&a.latest()));
        ended.iter().take(ENDED_RUNS).for_each(|r| self.push_run(&mut j, r));
        j.close(']');
        j.close('}');
        j.0
    }

    fn push_run(&self, j: &mut Json, r: &Run) {
        j.open('{');
        j.count("id", r.id as f64);
        j.pair("name", &r.name);
        j.count("generation", f64::from(r.generation));
        j.count("project", self.projects.iter().position(|p| *p == r.project).unwrap_or(0) as f64);
        j.pair("by", &r.submitter);
        j.pair("state", &r.state_name());
        j.pair("command", &r.template.words().iter().map(|w| if r.template.is_shell() { w.clone() } else { quote(w) }).collect::<Vec<_>>().join(" "));
        j.count("total", r.entries.len() as f64);
        j.count("done", f64::from(r.done));
        j.count("failed", f64::from(r.failed));
        j.count("submitted", r.submitted);
        j.count("latest", r.latest());
        j.count("ended", f64::from(u8::from(r.ended())));
        j.count("cpus", f64::from(r.limits.cpus));
        j.count("gpus", f64::from(r.limits.gpus));
        if let Some(h) = &r.hold {
            // After a kill, the state itself tells by whom.
            let who = if h.kill { None } else { Some(format!("stopped by {}", h.by)) };
            let reason = (!h.reason.is_empty()).then(|| h.reason.clone());
            j.pair("hold", &who.into_iter().chain(reason).collect::<Vec<_>>().join(": "));
        }
        // What runs now, with the names of the control groups.
        j.key("jobs");
        j.open('[');
        for i in r.running() {
            let Some(a) = r.attempt(i) else { continue };
            j.open('{');
            j.pair("unit", &format!("r{}-i{i}-a{}", r.id, a.number));
            j.pair("item", &r.entries[i as usize].item.text());
            j.count("cap", a.cap as f64);
            j.count("started", a.started);
            j.close('}');
        }
        j.close(']');
        j.close('}');
    }

    /// The items of one run: first what runs, then failures, then the newest results, then what waits.
    pub fn items(&self, run: u64, most: usize) -> String {
        let mut j = Json::default();
        j.open('[');
        if let Some(r) = self.state.runs.get(&run) {
            let mut all: Vec<_> = r.entries.iter().collect();
            let rank = |s: &Status| match s {
                Status::Running(_) => 0,
                Status::Failed(_) => 1,
                Status::Done => 2,
                Status::Waiting => 3,
            };
            let time = |e: &batchli_core::state::Entry| e.last.as_ref().map_or(0.0, |l| l.time);
            all.sort_by(|a, b| rank(&a.status).cmp(&rank(&b.status)).then(time(b).total_cmp(&time(a))));
            for e in all.into_iter().take(most) {
                j.open('{');
                j.pair("item", &e.item.text());
                j.pair("state", state_text(&e.status));
                j.count("attempts", f64::from(e.attempts));
                if let Some(l) = &e.last {
                    j.pair("cause", &l.cause.to_string());
                    match (l.signal, l.code) {
                        (Some(s), _) => j.pair("end", &signal_name(s)),
                        (None, Some(c)) => j.pair("end", &format!("exit code {c}")),
                        _ => {}
                    }
                    j.count("peak", l.peak as f64);
                    j.count("elapsed", l.elapsed);
                    j.count("cpu", l.cpu);
                }
                j.pair("values", &e.values.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("  "));
                j.close('}');
            }
        }
        j.close(']');
        j.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: &str = "0\tsubmitted\trun=1\ttime=100\tproject=/p\tname=x\tsubmitter=agent:1\tdirectory=/p\targ=./g\targ={}\tcpus=2\tgpus=0\titem=a\titem=b\n\
        0\tstarted\trun=1\tindex=0\tattempt=1\ttime=100\tcap=1000\tboot=b\n";
    const END: &str = "0\tended\trun=1\tindex=0\tattempt=1\ttime=150\tcause=ok\tcode=0\tpeak=5\telapsed=50\tcpu=9\tprogress=0\tmost=9\tvalue=s=1\n";

    #[test]
    fn what_was_held_is_a_mean_over_time() {
        let mut v = View::default();
        v.add(START).unwrap();
        assert_eq!(v.held(100.0, 200.0, 4, |s| s.memory), [[1000.0; 4]], "an open attempt lasts until now");
        v.add(END).unwrap();
        assert_eq!(v.held(100.0, 200.0, 4, |s| s.memory), [[1000.0, 1000.0, 0.0, 0.0]]);
        assert_eq!(v.held(0.0, 400.0, 2, |s| s.cpus), [[0.5, 0.0]]);
        assert_eq!(v.held(125.0, 145.0, 1, |s| s.cpus), [[2.0]]);
        assert_eq!(v.held(160.0, 200.0, 1, |s| s.cpus), [[0.0]]);
    }

    #[test]
    fn a_picture_has_the_progress() {
        let mut v = View::default();
        v.add(&(START.to_string() + END)).unwrap();
        let p = v.picture(200.0, 100.0, 2);
        assert!(p.contains(r#""done":1,"failed":0"#) && p.contains(r#""total":2"#), "{p}");
        assert!(v.items(1, 9).starts_with(r#"[{"item":"a","state":"done","attempts":1,"cause":"ok""#));
        assert_eq!(v.items(7, 9), "[]");
    }

    #[test]
    fn damage_is_an_error() {
        assert!(View::default().add("nonsense\n").is_err());
        assert!(View::default().add(END).is_err());
    }

    #[test]
    fn text_is_escaped() {
        let mut j = Json::default();
        j.text("a\"\\\n<");
        assert_eq!(j.0, r#""a\"\\\u000a<""#);
    }
}
