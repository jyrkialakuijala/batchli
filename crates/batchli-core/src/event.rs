//! What the journal records. The state of the queue is exactly the result of applying these events in order.

use crate::arguments::Limits;
use crate::items::Template;
use crate::message::Message;
use crate::outcome::Cause;
use std::collections::BTreeMap;

/// Separates the columns of an item in the journal.
pub const COLUMN: char = '\u{1f}';

/// One generation of an experiment, as it was submitted.
#[derive(Clone, Debug, PartialEq)]
pub struct Submission {
    pub run: u64,
    pub project: String,
    pub name: String,
    pub submitter: String,
    pub directory: String,
    pub template: Template,
    /// The service's own copy of the program, and the hash of the program.
    pub stored: Option<String>,
    pub hash: Option<String>,
    /// The columns of each item. Empty for a single command.
    pub items: Vec<Vec<String>>,
    pub limits: Limits,
    pub after: Vec<u64>,
    pub environment: Vec<(String, String)>,
    /// Names of variables whose values may be secret. The values are never in the journal.
    pub secrets: Vec<String>,
    pub time: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Ended {
    pub run: u64,
    pub item: u32,
    pub attempt: u32,
    pub time: f64,
    pub cause: Cause,
    /// The exit code. After a signal that the job recorded, 128 more than its number, as in a shell.
    pub code: Option<i32>,
    /// The signal that ended the program. Journals of the first days have only `code`.
    pub signal: Option<i32>,
    pub peak: u64,
    pub elapsed: f64,
    pub cpu: f64,
    pub progress: bool,
    /// The most memory that the project could use at that time.
    pub most: u64,
    pub values: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Submitted(Box<Submission>),
    Extended { run: u64, by: String, items: Vec<Vec<String>>, time: f64 },
    /// `tentative`: in memory that was granted to others, who did not use it. It is the first to go when they do.
    Started { run: u64, item: u32, attempt: u32, time: f64, cap: u64, boot: String, tentative: bool },
    /// A running job got a larger cap. `lent`: the part of it that is not in the pool, as all of a tentative job's cap.
    Raised { run: u64, item: u32, attempt: u32, time: f64, cap: u64, lent: u64 },
    Ended(Box<Ended>),
    /// Stopped (can be resumed) or killed (for good).
    Held { run: u64, kill: bool, by: String, reason: String, time: f64 },
    Resumed { run: u64, by: String, time: f64 },
    Retried { run: u64, by: String, time: f64 },
    /// Next in line, before all others, or back to its usual place.
    Promoted { run: u64, on: bool, by: String, time: f64 },
    Updated { run: u64, by: String, program: String, stored: Option<String>, hash: Option<String>, time: f64 },
}

fn push_items(m: &mut Message, items: &[Vec<String>]) {
    for columns in items {
        m.push("item", columns.join(&COLUMN.to_string()));
    }
}

fn read_items(m: &Message) -> Vec<Vec<String>> {
    m.all("item").map(|i| i.split(COLUMN).map(str::to_string).collect()).collect()
}

fn text(m: &Message, key: &str) -> Result<String, String> {
    m.need(key).map(str::to_string)
}

fn optional(m: &Message, key: &str) -> Option<String> {
    m.get(key).map(str::to_string)
}

/// The limits, also as they travel from the client to the service.
pub fn push_limits(m: &mut Message, l: &Limits) {
    m.push_some("timeout", l.timeout);
    m.push_some("jobs", l.jobs);
    m.push_some("memory", l.memory);
    m.push("cpus", l.cpus);
    m.push("gpus", l.gpus);
    if l.exclusive {
        m.push("exclusive", 1);
    }
    m.push_some("retries", l.retries);
}

pub fn read_limits(m: &Message) -> Result<Limits, String> {
    let limits = Limits {
        timeout: m.parse("timeout")?,
        jobs: m.parse("jobs")?,
        memory: m.parse("memory")?,
        cpus: m.number("cpus")?,
        gpus: m.number("gpus")?,
        exclusive: m.get("exclusive") == Some("1"),
        retries: m.parse("retries")?,
    };
    if limits.cpus == 0 || limits.jobs == Some(0) || limits.timeout.is_some_and(|t| !(t > 0.0 && t < 1e10)) {
        return Err("a limit is out of range".into());
    }
    Ok(limits)
}

pub fn push_template(m: &mut Message, t: &Template) {
    match t {
        Template::Shell(line) => m.push("shell", line),
        Template::Arguments(words) => words.iter().for_each(|w| m.push("arg", w)),
    }
}

pub fn read_template(m: &Message) -> Result<Template, String> {
    if let Some(line) = m.get("shell") {
        return Ok(Template::Shell(line.to_string()));
    }
    let words: Vec<String> = m.all("arg").map(str::to_string).collect();
    if words.is_empty() { Err("there is no command to run".into()) } else { Ok(Template::Arguments(words)) }
}

impl Event {
    pub fn run(&self) -> u64 {
        match self {
            Event::Submitted(s) => s.run,
            Event::Ended(e) => e.run,
            Event::Extended { run, .. }
            | Event::Started { run, .. }
            | Event::Raised { run, .. }
            | Event::Held { run, .. }
            | Event::Resumed { run, .. }
            | Event::Retried { run, .. }
            | Event::Promoted { run, .. }
            | Event::Updated { run, .. } => *run,
        }
    }

    pub fn encode(&self) -> Message {
        match self {
            Event::Submitted(s) => {
                let mut m = Message::new("submitted").with("run", s.run).with("time", s.time);
                m.push("project", &s.project);
                m.push("name", &s.name);
                m.push("submitter", &s.submitter);
                m.push("directory", &s.directory);
                push_template(&mut m, &s.template);
                m.push_some("stored", s.stored.as_ref());
                m.push_some("hash", s.hash.as_ref());
                push_limits(&mut m, &s.limits);
                s.after.iter().for_each(|a| m.push("after", a));
                s.environment.iter().for_each(|(k, v)| m.push("env", format!("{k}={v}")));
                s.secrets.iter().for_each(|k| m.push("secret", k));
                push_items(&mut m, &s.items);
                m
            }
            Event::Extended { run, by, items, time } => {
                let mut m = Message::new("extended").with("run", run).with("by", by).with("time", time);
                push_items(&mut m, items);
                m
            }
            Event::Started { run, item, attempt, time, cap, boot, tentative } => {
                let m = Message::new("started").with("run", run).with("index", item).with("attempt", attempt);
                let mut m = m.with("time", time).with("cap", cap).with("boot", boot);
                m.push_some("tentative", tentative.then_some(1));
                m
            }
            Event::Raised { run, item, attempt, time, cap, lent } => {
                let m = Message::new("raised").with("run", run).with("index", item).with("attempt", attempt);
                m.with("time", time).with("cap", cap).with("lent", lent)
            }
            Event::Ended(e) => {
                let mut m = Message::new("ended").with("run", e.run).with("index", e.item).with("attempt", e.attempt);
                m.push("time", e.time);
                m.push("cause", e.cause);
                m.push_some("code", e.code);
                m.push_some("signal", e.signal);
                m.push("peak", e.peak);
                m.push("elapsed", e.elapsed);
                m.push("cpu", e.cpu);
                m.push("progress", u8::from(e.progress));
                m.push("most", e.most);
                e.values.iter().for_each(|(k, v)| m.push("value", format!("{k}={v}")));
                m
            }
            Event::Held { run, kill, by, reason, time } => Message::new("held")
                .with("run", run)
                .with("kill", u8::from(*kill))
                .with("by", by)
                .with("reason", reason)
                .with("time", time),
            Event::Resumed { run, by, time } => Message::new("resumed").with("run", run).with("by", by).with("time", time),
            Event::Retried { run, by, time } => Message::new("retried").with("run", run).with("by", by).with("time", time),
            Event::Promoted { run, on, by, time } => {
                Message::new("promoted").with("run", run).with("on", u8::from(*on)).with("by", by).with("time", time)
            }
            Event::Updated { run, by, program, stored, hash, time } => {
                let mut m = Message::new("updated").with("run", run).with("by", by).with("program", program);
                m.push("time", time);
                m.push_some("stored", stored.as_ref());
                m.push_some("hash", hash.as_ref());
                m
            }
        }
    }

    pub fn decode(m: &Message) -> Result<Event, String> {
        let run = m.number("run")?;
        let time: f64 = m.number("time")?;
        let pair = |v: &str| {
            v.split_once('=').map(|(a, b)| (a.to_string(), b.to_string())).ok_or_else(|| format!("no '=' in {v:?}"))
        };
        Ok(match m.verb.as_str() {
            "submitted" => Event::Submitted(Box::new(Submission {
                run,
                time,
                project: text(m, "project")?,
                name: text(m, "name")?,
                submitter: text(m, "submitter")?,
                directory: text(m, "directory")?,
                template: read_template(m)?,
                stored: optional(m, "stored"),
                hash: optional(m, "hash"),
                items: read_items(m),
                limits: read_limits(m)?,
                after: m.all("after").map(|a| a.parse().map_err(|_| format!("bad after={a}"))).collect::<Result<_, _>>()?,
                environment: m.all("env").map(pair).collect::<Result<_, _>>()?,
                secrets: m.all("secret").map(str::to_string).collect(),
            })),
            "extended" => Event::Extended { run, by: text(m, "by")?, items: read_items(m), time },
            "started" => Event::Started {
                run,
                time,
                item: m.number("index")?,
                attempt: m.number("attempt")?,
                cap: m.number("cap")?,
                boot: text(m, "boot")?,
                tentative: m.get("tentative") == Some("1"),
            },
            "raised" => Event::Raised {
                run,
                time,
                item: m.number("index")?,
                attempt: m.number("attempt")?,
                cap: m.number("cap")?,
                lent: m.number("lent")?,
            },
            "ended" => Event::Ended(Box::new(Ended {
                run,
                time,
                item: m.number("index")?,
                attempt: m.number("attempt")?,
                cause: m.need("cause")?.parse()?,
                code: m.parse("code")?,
                signal: m.parse("signal")?,
                peak: m.number("peak")?,
                elapsed: m.number("elapsed")?,
                cpu: m.number("cpu")?,
                progress: m.get("progress") == Some("1"),
                most: m.number("most")?,
                values: m.all("value").map(pair).collect::<Result<_, _>>()?,
            })),
            "held" => {
                Event::Held { run, time, kill: m.get("kill") == Some("1"), by: text(m, "by")?, reason: text(m, "reason")? }
            }
            "resumed" => Event::Resumed { run, time, by: text(m, "by")? },
            "retried" => Event::Retried { run, by: text(m, "by")?, time },
            "promoted" => Event::Promoted { run, on: m.get("on") == Some("1"), by: text(m, "by")?, time },
            "updated" => Event::Updated {
                run,
                by: text(m, "by")?,
                time,
                program: text(m, "program")?,
                stored: optional(m, "stored"),
                hash: optional(m, "hash"),
            },
            other => return Err(format!("unknown event {other:?}")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yes_and_no_round_trip() {
        for on in [true, false] {
            round_trip(Event::Promoted { run: 3, on, by: "human".into(), time: 1.5 });
            round_trip(Event::Started { run: 1, item: 2, attempt: 3, time: 4.5, cap: 5, boot: "b".into(), tentative: on });
        }
    }

    fn round_trip(event: Event) {
        let line = event.encode().encode_line();
        assert!(!line.contains('\n'));
        assert_eq!(Event::decode(&Message::decode_line(&line).unwrap()).unwrap(), event);
    }

    fn submission() -> Submission {
        Submission {
            run: 7,
            project: "/p".into(),
            name: "sweep".into(),
            submitter: "agent:1".into(),
            directory: "/p/a b".into(),
            template: Template::Arguments(vec!["./g".into(), "a=b\tc\n".into(), String::new()]),
            stored: Some("/s/g".into()),
            hash: Some("abc".into()),
            items: vec![vec!["a b".into(), "c\n".into()], vec![String::new(), "x=y".into()]],
            limits: Limits { timeout: Some(1.5), jobs: Some(3), memory: Some(9), cpus: 2, gpus: 1, exclusive: true, retries: Some(0) },
            after: vec![1, 2],
            environment: vec![("A".into(), "b=c".into())],
            secrets: vec!["KEY".into(), "KEY2".into()],
            time: 1766600000.123456,
        }
    }

    #[test]
    fn submissions_round_trip() {
        round_trip(Event::Submitted(Box::new(submission())));
        let single = Submission {
            template: Template::Shell("a | b".into()),
            items: vec![],
            limits: Limits { cpus: 1, ..Limits::default() },
            stored: None,
            hash: None,
            after: vec![],
            environment: vec![],
            secrets: vec![],
            ..submission()
        };
        round_trip(Event::Submitted(Box::new(single)));
    }

    #[test]
    fn all_other_events_round_trip() {
        let values = BTreeMap::from([("score".to_string(), "0.9".to_string()), ("note".to_string(), "a = b".to_string())]);
        for event in [
            Event::Extended { run: 1, by: "agent:2".into(), items: vec![vec!["x".into()]], time: 2.0 },
            Event::Started { run: 1, item: 2, attempt: 3, time: 4.5, cap: 5, boot: "b".into(), tentative: false },
            Event::Raised { run: 1, item: 2, attempt: 3, time: 4.5, cap: 50, lent: 7 },
            Event::Ended(Box::new(Ended {
                run: 1,
                item: 2,
                attempt: 3,
                time: 0.1 + 0.2,
                cause: Cause::MemoryCap,
                code: Some(137),
                signal: Some(9),
                peak: 6,
                elapsed: 1e-9,
                cpu: 1e9,
                progress: true,
                most: u64::MAX,
                values,
            })),
            Event::Held { run: 1, kill: true, by: "human".into(), reason: "worse\nthan".into(), time: 1.0 },
            Event::Resumed { run: 1, by: "human".into(), time: 1.0 },
            Event::Retried { run: 1, by: "human".into(), time: 1.0 },
            Event::Updated { run: 1, by: "agent:2".into(), program: "./g2".into(), stored: None, hash: Some("h".into()), time: 1.0 },
        ] {
            assert_eq!(event.run(), 1);
            round_trip(event);
        }
    }

    #[test]
    fn damaged_events_are_errors() {
        for line in ["x\trun=1\ttime=1", "started\trun=1\ttime=1", "retried\ttime=1", "retried\trun=x\ttime=1", "submitted\trun=1\ttime=1"] {
            assert!(Event::decode(&Message::decode_line(line).unwrap()).is_err(), "{line}");
        }
    }

    #[test]
    fn limits_out_of_range_are_refused() {
        for line in ["r\tcpus=0\tgpus=0", "r\tcpus=1\tgpus=0\tjobs=0", "r\tcpus=1\tgpus=0\ttimeout=NaN", "r\tcpus=1\tgpus=0\ttimeout=-1"] {
            assert!(read_limits(&Message::decode_line(line).unwrap()).is_err(), "{line}");
        }
    }
}
