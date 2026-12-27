//! `batchli-top`: the queue in a terminal window, for people. It reads the journal, the reply `status` of the service, and
//! the control groups of the jobs. It changes something only through requests to the service, as `batchli` does.

use crate::computer;
use crate::server::{read_config, receive, socket, root};
use batchli_core::event::Event;
use batchli_core::message::Message;
use batchli_core::schedule::{cap, Config};
use batchli_core::state::{Run, State};
use std::collections::HashMap;
use std::fs::File;
use std::io::{IsTerminal, Read, Seek, SeekFrom, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const HELP: &str = "batchli-top: watch the queue of Batchli in a terminal

  --once    print the picture once and exit, as when the output is not a terminal
  --help

Keys: the arrows, Page Up, Page Down, Home and End choose an experiment, and q quits. For the chosen one:
  s  stop: running items end, and it can be resumed     r  resume
  x  kill: for good                                     f  repeat the failed items
  p  promote: it starts next, before all others, as soon as its memory and threads are free. p again undoes it
Stop and kill ask first, and only y means yes. NO_COLOR=1 turns colours off.
Bars: █ in use or done, ▒ granted but not in use, or running, · the rest.";

/// Seconds between two measurements.
const PERIOD: f64 = 2.0;
/// Time constant in seconds of the shown processor use.
const SMOOTH: f64 = 10.0;
/// Ended runs that are listed.
const ENDED_RUNS: usize = 50;
const WIDEST: usize = 130;
const GIB: f64 = (1u64 << 30) as f64;

static QUIT: AtomicBool = AtomicBool::new(false);
extern "C" fn quit(_: libc::c_int) {
    QUIT.store(true, Ordering::Relaxed);
}
/// Only so that `poll` returns when the size of the window changes.
extern "C" fn wake(_: libc::c_int) {}

type Key = (u64, u32, u32);

/// One job as measured.
#[derive(Clone, Copy, Debug, Default)]
struct Use {
    memory: f64,
    /// Threads, through a leaky integrator.
    busy: f64,
    seconds: f64,
    time: f64,
}

/// What only the service knows about a run.
#[derive(Clone, Debug, Default, PartialEq)]
struct Told {
    waits: Option<String>,
    left: Option<(f64, f64)>,
}

/// Everything that a picture needs.
#[derive(Default)]
struct View {
    state: State,
    /// In the order of their first submission, so that a project keeps its colour.
    projects: Vec<String>,
    offset: u64,
    uses: HashMap<Key, Use>,
    told: HashMap<u64, Told>,
    /// What the service tells about the AI model, and its queries.
    ai: Option<String>,
    ai_problem: Option<String>,
    queries: Vec<String>,
    problem: Option<String>,
    now: f64,
    total: f64,
    available: f64,
    load: f64,
}

impl View {
    /// Apply complete lines of the journal.
    fn add(&mut self, text: &str) -> Result<(), String> {
        for line in text.lines() {
            let (_, line) = line.split_once('\t').ok_or("a line without its hash")?;
            // The variables of environments are not needed, and may be private.
            let mut m = Message::decode_line(line)?;
            m.fields.retain(|(k, _)| k != "env" && k != "secret");
            let event = Event::decode(&m)?;
            self.state.apply(&event)?;
            if let Event::Submitted(s) = &event {
                if !self.projects.contains(&s.project) {
                    self.projects.push(s.project.clone());
                }
            }
        }
        Ok(())
    }

    fn read_journal(&mut self, path: PathBuf) -> Result<(), String> {
        let wrong = |e: std::io::Error| format!("{}: {e}", path.display());
        let mut file = File::open(&path).map_err(wrong)?;
        let size = file.metadata().map_err(wrong)?.len();
        if size < self.offset {
            // Another journal.
            (self.state, self.projects, self.offset) = Default::default();
        }
        if size == self.offset {
            return Ok(());
        }
        file.seek(SeekFrom::Start(self.offset)).map_err(wrong)?;
        let mut data = Vec::new();
        file.read_to_end(&mut data).map_err(wrong)?;
        // The last line may still be being written.
        let length = data.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        if let Err(e) = self.add(&String::from_utf8_lossy(&data[..length])) {
            (self.state, self.projects, self.offset) = Default::default();
            return Err(format!("the journal cannot be read: {e}"));
        }
        self.offset += length as u64;
        Ok(())
    }

    /// The reply lists the unfinished runs in the order of `State::active`. Something may have changed in between.
    fn read_status(&mut self, reply: &Message) {
        self.told.clear();
        self.ai = reply.get("ai").map(str::to_string);
        self.ai_problem = reply.get("ai_problem").map(str::to_string);
        self.queries = reply.all("query").map(str::to_string).collect();
        let lines: Vec<&str> = reply.all("run").collect();
        let mut from = 0;
        for run in self.state.active() {
            let start = format!("{} project={} state=", run.name, run.project);
            if let Some(i) = lines[from..].iter().position(|l| l.starts_with(&start)) {
                self.told.insert(run.id, tell(lines[from + i]));
                from += i + 1;
            }
        }
    }

    fn measure_jobs(&mut self) {
        let mut groups = HashMap::new();
        for entry in std::fs::read_dir(slice()).into_iter().flatten().flatten() {
            if let Some(key) = entry.file_name().to_str().and_then(key_of) {
                groups.insert(key, entry.path());
            }
        }
        let mut uses = HashMap::new();
        for run in self.state.active() {
            for (item, a) in run.running().filter_map(|i| Some((i, run.attempt(i)?))) {
                let key = (run.id, item, a.number);
                let read = |name: &str| std::fs::read_to_string(groups.get(&key)?.join(name)).ok();
                let (Some(memory), Some(cpu)) = (read("memory.stat"), read("cpu.stat")) else { continue };
                let (seconds, memory) = (computer::cpu_seconds(&cpu), computer::needed_memory(&memory) as f64);
                let busy = busy(self.uses.get(&key), seconds, self.now, a.started);
                uses.insert(key, Use { memory, busy, seconds, time: self.now });
            }
        }
        self.uses = uses;
    }

    fn refresh(&mut self) {
        self.now = computer::now();
        self.total = computer::memory("MemTotal").unwrap_or(0) as f64;
        self.available = computer::memory("MemAvailable").unwrap_or(0) as f64;
        let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
        self.load = load.split(' ').next().and_then(|l| l.parse().ok()).unwrap_or(0.0);
        let journal = root().and_then(|s| self.read_journal(s.join("journal")));
        self.measure_jobs();
        let status = ask(&Message::new("status")).map(|m| self.read_status(&m));
        if status.is_err() {
            self.told.clear();
            self.ai = None;
            self.ai_problem = None;
            self.queries.clear();
        }
        self.problem = status.and(journal).err();
    }
}

/// Threads that a job keeps busy: at first the mean since its start, then a leaky integrator.
fn busy(old: Option<&Use>, seconds: f64, now: f64, started: f64) -> f64 {
    match old {
        Some(o) if now > o.time => {
            let keep = (-(now - o.time) / SMOOTH).exp();
            keep * o.busy + (1.0 - keep) * (seconds - o.seconds).max(0.0) / (now - o.time)
        }
        Some(o) => o.busy,
        None => seconds / (now - started).max(1.0),
    }
}

fn slice() -> String {
    // SAFETY: getuid has no preconditions.
    let user = unsafe { libc::getuid() };
    format!("/sys/fs/cgroup/user.slice/user-{user}.slice/user@{user}.service/batchli.slice")
}

/// The run, item and attempt in the name of a unit, such as `batchli-b60cc5d3-r43-i9-a1.service`.
fn key_of(unit: &str) -> Option<Key> {
    let mut parts = unit.strip_prefix("batchli-")?.strip_suffix(".service")?.rsplit('-');
    let attempt = parts.next()?.strip_prefix('a')?.parse().ok()?;
    let item = parts.next()?.strip_prefix('i')?.parse().ok()?;
    Some((parts.next()?.strip_prefix('r')?.parse().ok()?, item, attempt))
}

fn ask(m: &Message) -> Result<Message, String> {
    let wrong = |e: std::io::Error| format!("the service does not answer. See: systemctl --user status batchlid ({e})");
    let mut stream = UnixStream::connect(socket()?).map_err(wrong)?;
    stream.set_read_timeout(Some(Duration::from_secs(3))).map_err(wrong)?;
    stream.write_all(m.encode().as_bytes()).map_err(wrong)?;
    receive(&stream).map_err(|e| format!("the service does not answer ({e})"))
}

/// The value of ` key=value` in a line of words.
fn word_of<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split(' ').find_map(|w| w.strip_prefix(key)?.strip_prefix('='))
}

fn tell(line: &str) -> Told {
    let field = |key: &str| line.rsplit_once(key).map(|(_, v)| v.split(' ').next().unwrap_or(""));
    let left = field(" time_left=").and_then(|v| v.split_once("..")).and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)));
    Told { waits: field(" waiting_for=").map(|w| w.replace('_', " ")), left }
}

/// Text in columns, with colours that do not count as columns.
struct Line {
    text: String,
    width: usize,
    colours: bool,
}

const BOLD: &str = "1";
const SOFT: &str = "2";
const RED: &str = "31";
/// Colours of the terminal's own palette, so that they suit its background. Red means failure.
const COLOURS: [&str; 6] = ["34", "33", "36", "35", "32", "94"];

/// Columns that a character takes in a terminal.
fn columns(c: char) -> usize {
    let wide = matches!(u32::from(c), 0x1100..=0x115f | 0x2e80..=0xa4cf | 0xac00..=0xd7a3 | 0xf900..=0xfaff
        | 0xfe30..=0xfe6f | 0xff00..=0xff60 | 0xffe0..=0xffe6 | 0x1f300..=0x1faff | 0x20000..=0x3fffd);
    1 + usize::from(wide)
}

/// Text that is safe in a terminal and fits.
fn fit(text: &str, most: usize) -> (String, usize) {
    let clean: Vec<char> = text.chars().map(|c| if c.is_control() { '?' } else { c }).collect();
    let full: usize = clean.iter().map(|&c| columns(c)).sum();
    if full <= most {
        return (clean.into_iter().collect(), full);
    }
    let (mut out, mut width) = (String::new(), 0);
    for c in clean {
        if width + columns(c) + 1 > most {
            break;
        }
        width += columns(c);
        out.push(c);
    }
    if most > 0 {
        out.push('…');
        width += 1;
    }
    (out, width)
}

impl Line {
    fn new(colours: bool) -> Self {
        Line { text: String::new(), width: 0, colours }
    }
    /// Add text with a style, cut to at most so many columns.
    fn add(&mut self, text: &str, style: &str, most: usize) {
        let (text, width) = fit(text, most);
        if self.colours && !style.is_empty() && width > 0 {
            self.text += &format!("\x1b[{style}m{text}\x1b[0m");
        } else {
            self.text += &text;
        }
        self.width += width;
    }
    fn to(&mut self, column: usize) {
        while self.width < column {
            self.text.push(' ');
            self.width += 1;
        }
    }
    /// A bar whose parts are fractions of its width: solid, hatched, and the rest dotted.
    fn bar(&mut self, solid: f64, hatched: f64, width: usize, style: &str) {
        let cells = |f: f64| {
            let n = (f.clamp(0.0, 1.0) * width as f64).round() as usize;
            // A little is not nothing, and nearly everything is not everything.
            if f > 0.0 && n == 0 { 1 } else if f < 1.0 && n == width && width > 1 { width - 1 } else { n }
        };
        let both = cells(solid + hatched);
        let first = if hatched > 0.0 && both > 1 { cells(solid).min(both - 1) } else { cells(solid).min(both) };
        self.add(&"█".repeat(first), style, width);
        self.add(&"▒".repeat(both - first), style, width);
        self.add(&"·".repeat(width - both), SOFT, width);
    }
}

fn gib(bytes: f64) -> String {
    let g = bytes / GIB;
    if g < 9.95 { format!("{g:.1}") } else { format!("{g:.0}") }
}

fn seconds(s: f64) -> String {
    if s > 0.0 && s < 9.95 { format!("{s:.1}") } else { format!("{s:.0}") }
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

/// Local time, with the day if it is not within the last 18 h.
fn clock(time: f64, now: f64, with_seconds: bool) -> String {
    // SAFETY: both pointers are valid for the call, and tm is plain data.
    let t = unsafe {
        let mut t: libc::tm = std::mem::zeroed();
        libc::localtime_r(&(time as libc::time_t), &mut t);
        t
    };
    if with_seconds {
        format!("{:02}:{:02}:{:02}", t.tm_hour, t.tm_min, t.tm_sec)
    } else if now - time > 64800.0 {
        format!("{:02}-{:02} {:02}:{:02}", t.tm_mon + 1, t.tm_mday, t.tm_hour, t.tm_min)
    } else {
        format!("{:02}:{:02}", t.tm_hour, t.tm_min)
    }
}

struct Picture {
    /// Always visible.
    head: Vec<String>,
    /// Scrolls.
    body: Vec<String>,
    /// The runs in the body, with their first line and how many lines they have.
    rows: Vec<(u64, usize, usize)>,
}

/// What can be done to a run, with its key.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    Stop,
    Kill,
    Resume,
    Retry,
    Promote,
    Demote,
}

impl Action {
    const ALL: [(u8, Action, &'static str, &'static str); 6] = [
        (b'p', Action::Promote, "promote", "p run next"),
        (b'p', Action::Demote, "promote", "p not next"),
        (b's', Action::Stop, "stop", "s stop"),
        (b'r', Action::Resume, "resume", "r resume"),
        (b'f', Action::Retry, "retry", "f repeat failed"),
        (b'x', Action::Kill, "kill", "x kill"),
    ];

    fn possible(self, r: &Run) -> bool {
        match self {
            Action::Stop => r.unfinished() && r.hold.is_none(),
            Action::Kill => r.unfinished() && !r.killed(),
            Action::Resume => r.hold.is_some() && !r.killed() && r.ended(),
            Action::Retry => r.failed > 0 && r.hold.is_none(),
            Action::Promote => r.waiting() > 0 && r.hold.is_none() && r.promoted.is_none(),
            Action::Demote => r.promoted.is_some(),
        }
    }
    fn verb(self) -> &'static str {
        Self::ALL.iter().find(|a| a.1 == self).map_or("", |a| a.2)
    }
    /// A question before work is lost.
    fn question(self, r: &Run) -> Option<String> {
        let count = |n: usize, what: &str| format!("{} {what}", plural(n, "item"));
        let jobs = format!("{} and {}", count(r.running().len(), "running"), count(r.waiting(), "waiting"));
        let version = if r.generation > 1 { format!(" v{}", r.generation) } else { String::new() };
        match self {
            Action::Stop => Some(format!("Stop {}{version} of {}, with {jobs}? y/n", r.name, r.submitter)),
            Action::Kill => Some(format!("Kill {}{version} of {} for good, with {jobs}? y/n", r.name, r.submitter)),
            Action::Resume | Action::Retry | Action::Promote | Action::Demote => None,
        }
    }
    /// Ask the service, and tell what came of it.
    fn carry_out(self, r: &Run) -> String {
        // An agent that uses this program is still an agent.
        let by = crate::client::submitter(&|k| std::env::var(k).ok(), true);
        let m = Message::new(self.verb()).with("project", &r.project).with("name", &r.name).with("run", r.id);
        let m = m.with("on", u8::from(self != Action::Demote));
        match ask(&m.with("directory", &r.directory).with("submitter", by)) {
            Ok(m) if m.verb == "error" => format!("✕ {}. {}", m.get("problem").unwrap_or("refused"), m.get("hint").unwrap_or("")),
            Ok(_) if self == Action::Promote => format!("{} starts next, as soon as there is room", r.name),
            Ok(_) if self == Action::Demote => format!("{} is back in its usual place", r.name),
            Ok(m) => format!("{}: {}", r.name, m.get("state").unwrap_or("done")),
            Err(e) => format!("✕ {e}"),
        }
    }
}

/// What the person has chosen and is asked.
#[derive(Default)]
struct Control {
    chosen: Option<u64>,
    /// Waits for y. The run is named by its number, so the answer cannot reach another one.
    asked: Option<(Action, u64)>,
    said: Option<String>,
}

impl View {
    fn colour(&self, project: &str) -> &'static str {
        COLOURS[self.projects.iter().position(|p| p == project).unwrap_or(0) % COLOURS.len()]
    }

    fn picture(&self, config: &Config, width: usize, colours: bool, chosen: Option<u64>) -> Picture {
        let width = width.min(WIDEST);
        let runs: Vec<&Run> = self.state.active().collect();
        let (mut jobs, mut tentative, mut cap, mut cpus, mut used, mut busy) = (0, 0, 0.0, 0, 0.0, 0.0);
        for (r, i) in runs.iter().flat_map(|r| r.running().map(move |i| (r, i))) {
            let Some(a) = r.attempt(i) else { continue };
            let u = self.uses.get(&(r.id, i, a.number)).copied().unwrap_or_default();
            jobs += 1;
            // A tentative job uses what was granted to others.
            tentative += usize::from(a.tentative);
            cap += if a.tentative { 0.0 } else { a.cap as f64 };
            cpus += r.limits.cpus;
            used += u.memory.min(a.cap as f64);
            busy += u.busy;
        }
        let waiting = runs.iter().filter(|r| r.running().len() == 0).count();

        let mut head = Vec::new();
        let mut line = Line::new(colours);
        let doing = match (jobs, waiting) {
            (0, 0) => "nothing runs or waits".to_string(),
            (0, w) => format!("nothing runs, {} waiting", plural(w, "experiment")),
            (j, 0) => format!("{} running", plural(j, "job")),
            (j, w) => format!("{} running, {} waiting", plural(j, "job"), plural(w, "experiment")),
        };
        let doing = if tentative > 0 { format!("{doing}, {tentative} tentative") } else { doing };
        line.add("Batchli  ", BOLD, width);
        line.add(&doing, "", width.saturating_sub(line.width + 10));
        line.to(width.saturating_sub(8));
        line.add(&clock(self.now, self.now, true), SOFT, width - line.width.min(width));
        head.push(line.text);
        if let Some(p) = &self.problem {
            let mut line = Line::new(colours);
            line.add(&format!("✕ {p}"), RED, width);
            head.push(line.text);
        }
        let (pool, threads) = (config.pool_memory as f64, f64::from(config.pool_cpus));
        let outside = (self.total - self.available).max(0.0);
        let bar = (width / 3).clamp(8, 40);
        for (name, solid, hatched, all, text) in [
            ("Memory", used, (cap - used).max(0.0), pool, format!("{} of {} GiB used, {} granted", gib(used), gib(pool), gib(cap))),
            ("Threads", busy, f64::from(cpus) - busy, threads, format!("{busy:.1} of {threads} busy, {cpus} granted")),
            (
                "Computer",
                outside,
                0.0,
                self.total,
                format!("{} of {} GiB available, load {:.1}", gib(self.available), gib(self.total), self.load),
            ),
        ] {
            let mut line = Line::new(colours);
            line.add(name, "", width);
            line.to(9);
            line.bar(solid / all.max(1.0), hatched.max(0.0) / all.max(1.0), bar.min(width.saturating_sub(9)), "");
            line.to(line.width + 2);
            line.add(&text, "", width.saturating_sub(line.width));
            head.push(line.text);
        }
        if let Some(problem) = &self.ai_problem {
            let mut line = Line::new(colours);
            line.add("AI model", "", width);
            line.to(9);
            line.add(problem, RED, width.saturating_sub(9));
            head.push(line.text);
        }
        if let Some(ai) = &self.ai {
            let number = |key: &str| word_of(ai, key).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
            let (running, places) = (number("running"), number("queries"));
            let mut line = Line::new(colours);
            line.add("AI model", "", width);
            line.to(9);
            line.bar(running / places.max(1.0), 0.0, bar.min(width.saturating_sub(9)), "");
            line.to(line.width + 2);
            let of = |limit: f64, text: String| if limit > 0.0 { format!(" of {text}") } else { String::new() };
            let thousand = |key: &str| format!("{:.0}k", number(key) / 1000.0);
            let mut text = format!("{running}{} queries, {} waiting", of(places, places.to_string()), number("waiting"));
            text += &format!(", {}{} tokens of context", thousand("context"), of(number("context_limit"), thousand("context_limit")));
            line.add(&text, "", width.saturating_sub(line.width));
            head.push(line.text);
        }
        head.push(String::new());

        let (mut body, mut rows) = (Vec::new(), Vec::new());
        for s in &self.queries {
            body.push(self.query(s, width, colours));
        }
        if !self.queries.is_empty() {
            body.push(String::new());
        }
        for r in runs {
            rows.push((r.id, body.len(), 2));
            body.extend(self.unfinished(r, config, width, colours, chosen == Some(r.id)));
        }
        let mut ended: Vec<&Run> = self.state.runs.values().filter(|r| r.ended()).collect();
        ended.sort_by(|a, b| b.latest().total_cmp(&a.latest()));
        if !ended.is_empty() {
            let mut line = Line::new(colours);
            line.add("Ended", BOLD, width);
            body.push(line.text);
        }
        for r in ended.into_iter().take(ENDED_RUNS) {
            rows.push((r.id, body.len(), 1));
            body.push(self.ended(r, width, colours, chosen == Some(r.id)));
        }
        Picture { head, body, rows }
    }

    /// One query to the AI model: what it does, for how long, for which run or project, and who asked.
    fn query(&self, told: &str, width: usize, colours: bool) -> String {
        let get = |key: &str| word_of(told, key).unwrap_or("");
        let project = get("project");
        let last = project.rsplit('/').next().unwrap_or("");
        let running = get("state") == "running";
        let mut line = Line::new(colours);
        line.add(if running { "▶ " } else { "· " }, self.colour(project), width);
        line.add(if get("run").is_empty() { last } else { get("run") }, BOLD, width.saturating_sub(line.width).min(30));
        if !get("run").is_empty() {
            line.add(&format!("  {last}"), SOFT, width.saturating_sub(line.width));
        }
        let time = seconds(get("seconds").parse().unwrap_or(0.0));
        let what = if running { format!("  AI query for {time} s") } else { format!("  waits for the AI model for {time} s") };
        line.add(&what, "", width.saturating_sub(line.width));
        line.add(&format!("  {}", get("by")), SOFT, width.saturating_sub(line.width));
        line.text
    }

    /// The name and project of a run, in so many columns.
    fn name(&self, line: &mut Line, r: &Run, end: usize) {
        let project = r.project.rsplit('/').next().unwrap_or("");
        let room = end.saturating_sub(line.width + 1);
        let version = if r.generation > 1 { format!(" v{}", r.generation) } else { String::new() };
        let beside = (project.chars().count() + 2).min(room / 2);
        line.add(&(r.name.clone() + &version), BOLD, room - beside);
        line.add("  ", "", room);
        line.add(project, self.colour(&r.project), end.saturating_sub(line.width + 1));
        line.to(end);
    }

    /// What a run waits for, with the amount that its next item needs.
    fn need(&self, r: &Run, config: &Config, reason: &str) -> String {
        let Some(item) = r.first_waiting().filter(|_| reason.starts_with("memory") || reason == "cpus") else { return reason.into() };
        let memory = gib(cap(&self.state, config, r, item) as f64);
        match reason.strip_prefix("memory") {
            Some(rest) => format!("{memory} GiB memory{rest}"),
            None => plural(r.limits.cpus as usize, "thread"),
        }
    }

    /// Two lines and an empty one: what it is and what it waits for, then its progress.
    fn unfinished(&self, r: &Run, config: &Config, width: usize, colours: bool, chosen: bool) -> [String; 3] {
        let told = self.told.get(&r.id).cloned().unwrap_or_default();
        let (running, total) = (r.running().len(), r.entries.len().max(1) as f64);
        let mut first = Line::new(colours);
        let right = match (&told, running) {
            (_, 0) if r.hold.is_some() => r.state_name(),
            (Told { waits: Some(w), .. }, 0) => format!("waits for {}", self.need(r, config, w)),
            (_, 0) => "waits".into(),
            (Told { left: Some((_, b)), .. }, _) if *b <= 0.0 => "longer than expected".into(),
            (Told { left: Some((a, b)), .. }, _) => format!("{} to {} s left", seconds(*a), seconds(*b)),
            _ => {
                let since = r.running().filter_map(|i| r.attempt(i)).map(|a| a.started).fold(self.now, f64::min);
                format!("{} s so far", seconds(self.now - since))
            }
        };
        let right = if r.promoted.is_some() && r.waiting() > 0 { format!("next: {right}") } else { right };
        let (right, columns) = fit(&right, width / 2);
        first.add(if chosen { "▶ " } else { "" }, BOLD, width);
        self.name(&mut first, r, width.saturating_sub(columns));
        first.add(&right, SOFT, columns);

        let mut second = Line::new(colours);
        second.add("  ", "", width);
        let ended = f64::from(r.done + r.failed) / total;
        second.bar(ended, running as f64 / total, (width / 3).clamp(8, 40), self.colour(&r.project));
        second.add(&format!("  {} of {}", r.done, r.entries.len()), "", width.saturating_sub(second.width));
        if r.failed > 0 {
            second.add(&format!("  ✕ {} failed", r.failed), RED, width.saturating_sub(second.width));
        }
        if running > 0 {
            let own = r.running().filter_map(|i| Some(((r.id, i, r.attempt(i)?.number), r.attempt(i)?.cap)));
            let (mut used, mut cap, mut busy) = (0.0, 0.0, 0.0);
            for (key, c) in own {
                let u = self.uses.get(&key).copied().unwrap_or_default();
                (used, cap, busy) = (used + u.memory, cap + c as f64, busy + u.busy);
            }
            let text = format!("  {running} running, {} of {} GiB, {busy:.1} threads", gib(used), gib(cap));
            second.add(&text, SOFT, width.saturating_sub(second.width));
        }
        [first.text, second.text, String::new()]
    }

    fn ended(&self, r: &Run, width: usize, colours: bool, chosen: bool) -> String {
        let good = r.failed == 0 && r.hold.is_none();
        let mut line = Line::new(colours);
        let mark = if good { "✓" } else if r.hold.is_some() { "■" } else { "✕" };
        line.add(mark, if r.failed > 0 { RED } else { SOFT }, width);
        line.add(if chosen { "▶" } else { " " }, BOLD, width);
        line.add(&clock(r.latest(), self.now, false), SOFT, width.saturating_sub(line.width));
        line.to(14);
        let mut right = format!("{} of {}", r.done, r.entries.len());
        if r.failed > 0 {
            right += &format!(", {} failed", r.failed);
        }
        if r.hold.is_some() {
            right += &format!(", {}", r.state_name());
        }
        let (right, columns) = fit(&right, width / 2);
        self.name(&mut line, r, width.saturating_sub(columns).max(14));
        line.add(&right, if r.failed > 0 { RED } else { "" }, width.saturating_sub(line.width));
        line.text
    }
}

/// Puts the terminal back as it was, also after a panic.
struct Terminal {
    before: libc::termios,
    shown: Vec<String>,
}

impl Terminal {
    fn new() -> Result<Self, String> {
        // SAFETY: the pointers are valid for the calls, termios is plain data, and the handlers only set an atomic.
        let before = unsafe {
            let mut before: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut before) != 0 {
                return Err(format!("the terminal: {}", std::io::Error::last_os_error()));
            }
            let mut raw = before;
            raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG);
            raw.c_iflag &= !(libc::IXON | libc::ICRNL);
            libc::tcsetattr(0, libc::TCSANOW, &raw);
            for s in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                libc::signal(s, quit as *const () as libc::sighandler_t);
            }
            libc::signal(libc::SIGWINCH, wake as *const () as libc::sighandler_t);
            before
        };
        let t = Terminal { before, shown: Vec::new() };
        // The other screen, no cursor, no wrapping, and a title for the window.
        print!("\x1b[?1049h\x1b[?25l\x1b[?7l\x1b]0;Batchli\x07");
        Ok(t)
    }

    /// Columns and lines.
    fn size() -> (usize, usize) {
        // SAFETY: winsize is plain data, and the pointer is valid for the call.
        let s = unsafe {
            let mut s: libc::winsize = std::mem::zeroed();
            if libc::ioctl(1, libc::TIOCGWINSZ, &mut s) != 0 {
                return (80, 24);
            }
            s
        };
        if s.ws_col == 0 || s.ws_row == 0 { (80, 24) } else { (s.ws_col.into(), s.ws_row.into()) }
    }

    /// Write only the lines that differ, so that the terminal has little to do. False if nobody reads any more.
    fn show(&mut self, lines: Vec<String>) -> bool {
        let mut out = String::new();
        if self.shown.len() != lines.len() {
            out += "\x1b[2J";
            self.shown.clear();
        }
        for (i, line) in lines.iter().enumerate() {
            if self.shown.get(i) != Some(line) {
                out += &format!("\x1b[{};1H\x1b[2K{line}", i + 1);
            }
        }
        self.shown = lines;
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(out.as_bytes()).and_then(|()| stdout.flush()).is_ok()
    }

    /// Wait for keys. Empty after the time, or when a signal arrives.
    fn keys(&self, wait: f64) -> Vec<u8> {
        let mut fd = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
        let mut bytes = [0u8; 64];
        // SAFETY: the pointers are valid for the calls, and the length is that of the array.
        unsafe {
            if libc::poll(&mut fd, 1, (wait.max(0.0) * 1000.0).ceil() as libc::c_int) <= 0 {
                return Vec::new();
            }
            let n = libc::read(0, bytes.as_mut_ptr().cast(), bytes.len());
            if n <= 0 {
                // The window is gone.
                QUIT.store(true, Ordering::Relaxed);
            }
            bytes[..n.max(0) as usize].to_vec()
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // Errors no longer matter here: the window may have closed.
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(b"\x1b[?7h\x1b[?25h\x1b[?1049l").and_then(|()| stdout.flush());
        // SAFETY: `before` was filled by tcgetattr.
        unsafe {
            libc::tcsetattr(0, libc::TCSANOW, &self.before);
        }
    }
}

/// A key that a terminal sent, and what is left. A sequence that is not known counts as one key.
fn key(bytes: &[u8]) -> (&[u8], &[u8]) {
    let length = match bytes {
        [27, b'[' | b'O', rest @ ..] => 2 + rest.iter().position(|b| (0x40..=0x7e).contains(b)).map_or(rest.len(), |i| i + 1),
        [] => 0,
        _ => 1,
    };
    bytes.split_at(length)
}

impl Control {
    /// React to the keys. False to quit.
    fn press(&mut self, mut keys: &[u8], state: &State, p: &Picture, page: usize, act: &mut dyn FnMut(Action, &Run) -> String) -> bool {
        while !keys.is_empty() {
            let (key, rest) = key(keys);
            keys = rest;
            if !self.one(key, state, p, page, act) {
                return false;
            }
        }
        true
    }

    fn one(&mut self, key: &[u8], state: &State, p: &Picture, page: usize, act: &mut dyn FnMut(Action, &Run) -> String) -> bool {
        self.said = None;
        if let Some((action, id)) = self.asked.take() {
            // It may have ended while the question was on the screen.
            match state.runs.get(&id).filter(|r| action.possible(r)) {
                Some(r) if key == b"y" => self.said = Some(act(action, r)),
                Some(_) => self.said = Some(format!("Nothing was done: {} needs y", action.verb())),
                None => self.said = Some("Nothing was done: it has ended".into()),
            }
            return !matches!(key, [3 | 4]);
        }
        let last = p.rows.len().saturating_sub(1);
        let at = p.rows.iter().position(|(id, ..)| Some(*id) == self.chosen);
        // A page in runs: until the lines between them fill it.
        let far = |i: usize| p.rows[i].1.abs_diff(p.rows[at.unwrap_or(0)].1) < page.saturating_sub(2).max(1);
        let to = match key {
            [b'q' | b'Q' | 3 | 4] => return false,
            // Escape first drops the choice.
            [27] if self.chosen.is_none() => return false,
            [27] => {
                self.chosen = None;
                return true;
            }
            _ if p.rows.is_empty() => return true,
            b"\x1b[A" | b"\x1bOA" | b"k" => at.map_or(0, |i| i.saturating_sub(1)),
            b"\x1b[B" | b"\x1bOB" | b"j" => at.map_or(0, |i| (i + 1).min(last)),
            b"\x1b[5~" => (0..=at.unwrap_or(0)).find(|&i| far(i)).unwrap_or(0),
            b"\x1b[6~" | b" " => (at.unwrap_or(0)..=last).rev().find(|&i| far(i)).unwrap_or(last),
            b"\x1b[H" | b"\x1bOH" | b"\x1b[1~" | b"g" => 0,
            b"\x1b[F" | b"\x1bOF" | b"\x1b[4~" | b"G" => last,
            [k] => {
                let run = self.chosen.and_then(|id| state.runs.get(&id));
                // One key may have two meanings, of which one is possible.
                let of_key = || Action::ALL.into_iter().filter(|a| a.0 == *k).map(|a| a.1);
                let possible = of_key().find(|a| run.is_some_and(|r| a.possible(r)));
                let Some(action) = possible.or_else(|| of_key().next()) else { return true };
                let Some(r) = run else {
                    self.said = Some("First choose an experiment with ↑ or ↓".into());
                    return true;
                };
                if !action.possible(r) {
                    self.said = Some(format!("There is nothing to {} in {}", action.verb(), r.name));
                } else if action.question(r).is_some() {
                    self.asked = Some((action, r.id));
                } else {
                    self.said = Some(act(action, r));
                }
                return true;
            }
            _ => return true,
        };
        self.chosen = Some(p.rows[to].0);
        true
    }

    /// The last line: a question, an answer, or the keys that do something now.
    fn foot(&self, state: &State, colours: bool, width: usize, hidden: (usize, usize)) -> String {
        let mut line = Line::new(colours);
        let question = self.asked.and_then(|(action, id)| action.question(state.runs.get(&id)?));
        if let Some(text) = question.as_ref().or(self.said.as_ref()) {
            // The end of a question must stay visible.
            let (start, end) = text.split_at(if question.is_some() { text.len() - 5 } else { text.len() });
            line.add(start, BOLD, width.saturating_sub(end.len()));
            line.add(end, BOLD, width.saturating_sub(line.width));
            return line.text;
        }
        let chosen = self.chosen.and_then(|id| state.runs.get(&id));
        let mut words = vec!["q quit".to_string(), "↑↓ choose".into()];
        if let Some(r) = chosen {
            words.extend(Action::ALL.iter().filter(|a| a.1.possible(r)).map(|a| a.3.to_string()));
        }
        if hidden != (0, 0) {
            words.push(format!("{} lines above, {} below", hidden.0, hidden.1));
        }
        line.add(&words.join("   "), SOFT, width);
        line.text
    }
}

/// The lines of the screen: the head, a part of the body with the chosen run in it, and the last line.
fn compose(p: Picture, height: usize, first: &mut usize, control: &Control, state: &State, colours: bool, width: usize) -> Vec<String> {
    let room = height.saturating_sub(p.head.len() + 1);
    if let Some((_, start, length)) = p.rows.iter().find(|(id, ..)| Some(*id) == control.chosen) {
        // The first run also shows what is above it, such as a title.
        let start = if *start <= 1 { 0 } else { *start };
        *first = (*first).max((start + length).saturating_sub(room)).min(start);
    }
    *first = (*first).min(p.body.len().saturating_sub(room));
    let below = p.body.len().saturating_sub(*first + room);
    let mut lines = p.head;
    lines.extend(p.body.into_iter().skip(*first).take(room));
    lines.resize(height.saturating_sub(1), String::new());
    lines.push(control.foot(state, colours, width, (*first, below)));
    lines
}

pub fn main(words: Vec<String>) -> i32 {
    let mut once = !(std::io::stdout().is_terminal() && std::io::stdin().is_terminal());
    for w in &words {
        match w.as_str() {
            "--once" => once = true,
            "--help" | "-h" => {
                println!("{HELP}");
                return 0;
            }
            _ => {
                eprintln!("problem=there is no option {w:?}\nhint=See: batchli-top --help");
                return 2;
            }
        }
    }
    let result = if once { print_once() } else { watch() };
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("problem={e}");
            1
        }
    }
}

fn colours() -> bool {
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
}

fn print_once() -> Result<(), String> {
    let config = read_config()?;
    let mut view = View::default();
    view.refresh();
    let width = std::env::var("COLUMNS").ok().and_then(|c| c.parse().ok()).unwrap_or(Terminal::size().0);
    let p = view.picture(&config, width.max(20), colours(), None);
    let text: String = p.head.iter().chain(&p.body).map(|l| l.trim_end().to_string() + "\n").collect();
    // A reader such as `head` may close early.
    let _ = std::io::stdout().write_all(text.as_bytes());
    Ok(())
}

fn watch() -> Result<(), String> {
    let mut config = read_config()?;
    let mut view = View::default();
    let (mut first, mut next, mut control) = (0, 0.0, Control::default());
    let colours = colours();
    let mut terminal = Terminal::new()?;
    while !QUIT.load(Ordering::Relaxed) {
        let now = computer::now();
        // The second condition: the clock of the computer was set back.
        if now >= next || next - now > PERIOD {
            view.refresh();
            // The settings may change while this runs. A mistake in them is the business of the service.
            config = read_config().unwrap_or(config);
            next = now + PERIOD;
        }
        let (width, height) = Terminal::size();
        let p = view.picture(&config, width.max(20), colours, control.chosen);
        let page = height.saturating_sub(p.head.len() + 1);
        let shown = Picture { head: Vec::new(), body: Vec::new(), rows: p.rows.clone() };
        if !terminal.show(compose(p, height, &mut first, &control, &view.state, colours, width)) {
            break;
        }
        let keys = terminal.keys(next - computer::now());
        let mut acted = false;
        let mut act = |action: Action, r: &Run| {
            acted = true;
            action.carry_out(r)
        };
        if !control.press(&keys, &view.state, &shown, page, &mut act) {
            break;
        }
        if acted {
            // Show at once what it did.
            next = 0.0;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const JOURNAL: &str = "0\tsubmitted\trun=1\ttime=100\tproject=/p/one\tname=sweep\tsubmitter=agent:1\tdirectory=/p\targ=./g\targ={}\tcpus=2\tgpus=0\tenv=A=private\titem=a\titem=b\titem=c\titem=d\n\
        0\tstarted\trun=1\tindex=0\tattempt=1\ttime=100\tcap=2147483648\tboot=b\n\
        0\tstarted\trun=1\tindex=1\tattempt=1\ttime=100\tcap=2147483648\tboot=b\n\
        0\tended\trun=1\tindex=0\tattempt=1\ttime=150\tcause=ok\tcode=0\tpeak=5\telapsed=50\tcpu=9\tprogress=0\tmost=9\n";

    fn view() -> View {
        let mut v = View { now: 200.0, total: 128.0 * GIB, available: 64.0 * GIB, ..View::default() };
        v.add(JOURNAL).unwrap();
        v.uses.insert((1, 1, 1), Use { memory: GIB, busy: 1.5, ..Use::default() });
        v
    }
    fn config() -> Config {
        Config::for_computer(128 << 30, 32, 0)
    }
    fn all(p: Picture) -> String {
        p.head.into_iter().chain(p.body).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn a_picture_shows_allocation_and_progress() {
        let mut v = view();
        v.read_status(&Message::new("status").with("run", "sweep project=/p/one state=running done=1/4 running=1 time_left=3..70.5 by=agent:1"));
        let text = all(v.picture(&config(), 100, false, None));
        for part in ["1 job running", "1.0 of 90 GiB used, 2.0 granted", "1.5 of 29 busy, 2 granted", "64 of 128 GiB available"] {
            assert!(text.contains(part), "{part} is not in\n{text}");
        }
        for part in ["sweep  one", "3.0 to 70 s left", "1 of 4  1 running, 1.0 of 2.0 GiB, 1.5 threads"] {
            assert!(text.contains(part), "{part} is not in\n{text}");
        }
        v.read_status(&Message::new("status").with("run", "sweep project=/p/one state=running time_left=0..0 by=agent:1"));
        assert!(all(v.picture(&config(), 100, false, None)).contains("longer than expected"));
        assert!(!text.contains('\x1b') && !text.contains("private"));
        assert!(v.state.runs[&1].environment.is_empty());
    }

    #[test]
    fn every_line_fits_the_window() {
        let mut v = view();
        v.problem = Some("something long ".repeat(20));
        let long = JOURNAL.replace("run=1", "run=2").replace("sweep", &"名前-long-".repeat(20)).replace("/p/one", &format!("/p/{}", "x".repeat(90)));
        v.add(&long).unwrap();
        v.add("0\tended\trun=2\tindex=1\tattempt=1\ttime=150\tcause=error\tcode=1\tpeak=5\telapsed=50\tcpu=9\tprogress=0\tmost=9\n").unwrap();
        v.add("0\theld\trun=2\tkill=1\tby=agent:a-very-long-name-of-an-agent\treason=\ttime=160\n").unwrap();
        for width in 20..200 {
            for line in all(v.picture(&config(), width, false, Some(2))).lines() {
                assert!(line.chars().map(columns).sum::<usize>() <= width, "{width}: {line}");
            }
        }
    }

    #[test]
    fn control_characters_never_reach_the_terminal() {
        assert_eq!(fit("a\x1b[2Jb\n", 80).0, "a?[2Jb?");
        assert_eq!(fit("abcdef", 4), ("abc…".into(), 4));
        assert_eq!(fit("名前名前", 4), ("名…".into(), 3));
        assert_eq!(fit("abc", 0), (String::new(), 0));
    }

    #[test]
    fn a_bar_does_not_hide_small_parts() {
        let bar = |solid, hatched| {
            let mut l = Line::new(false);
            l.bar(solid, hatched, 10, "");
            l.text
        };
        assert_eq!(bar(0.0, 0.0), "··········");
        assert_eq!(bar(0.001, 0.0), "█·········");
        assert_eq!(bar(0.999, 0.0), "█████████·");
        assert_eq!(bar(1.0, 0.0), "██████████");
        assert_eq!(bar(0.5, 0.2), "█████▒▒···");
        assert_eq!(bar(0.99, 0.01), "█████████▒");
        assert_eq!(bar(2.0, 1.0), "█████████▒");
    }

    #[test]
    fn queries_to_the_ai_model_are_shown() {
        let mut v = view();
        assert!(!all(v.picture(&config(), 100, false, None)).contains("AI"));
        v.read_status(&Message::new("status").with("ai_problem", "no gate at 127.0.0.1:9931: in use"));
        assert!(all(v.picture(&config(), 100, false, None)).contains("AI model no gate at 127.0.0.1:9931: in use"));
        let status = Message::new("status").with("ai", "running=1 waiting=1 context=14200 queries=8 context_limit=131072");
        let status = status.with("query", "7 project=/p/one state=running seconds=65 run=review by=agent:1");
        v.read_status(&status.with("query", "8 project=/p/two state=waiting seconds=5 by=human"));
        let text = all(v.picture(&config(), 100, false, None));
        for part in ["1 of 8 queries, 1 waiting, 14k of 131k tokens of context", "▶ review  one  AI query for 65 s", "· two  waits for the AI model for 5.0 s"] {
            assert!(text.contains(part), "{part}\n{text}");
        }
    }

    #[test]
    fn the_service_tells_why_a_run_waits() {
        let t = tell("x project=/p state=waiting done=0/3 running=0 waiting_for=a_large_job by=agent:1");
        assert_eq!(t, Told { waits: Some("a large job".into()), left: None });
        assert_eq!(tell("x project=/p state=running time_left=1..2.5 by=human").left, Some((1.0, 2.5)));
    }

    #[test]
    fn runs_with_the_same_name_keep_their_order() {
        let mut v = view();
        v.add(&JOURNAL.lines().take(1).map(|l| l.replace("run=1", "run=2") + "\n").collect::<String>()).unwrap();
        let line = |why: &str| format!("sweep project=/p/one state=waiting waiting_for={why} by=agent:1");
        v.read_status(&Message::new("status").with("run", line("x")).with("run", line("y")));
        assert_eq!((v.told[&1].waits.as_deref(), v.told[&2].waits.as_deref()), (Some("x"), Some("y")));
    }

    #[test]
    fn units_have_keys() {
        assert_eq!(key_of("batchli-b60cc5d3-r43-i9-a1.service"), Some((43, 9, 1)));
        assert_eq!(key_of("batchli-relay.service"), None);
        assert_eq!(key_of("memory.max"), None);
    }

    #[test]
    fn processor_use_is_smoothed() {
        assert_eq!(busy(None, 50.0, 200.0, 100.0), 0.5);
        let old = Use { busy: 1.0, seconds: 10.0, time: 100.0, ..Use::default() };
        let new = busy(Some(&old), 40.0, 110.0, 0.0);
        assert!((new - (1.0 + 2.0 * (1.0 - (-1f64).exp()))).abs() < 1e-9);
    }

    /// Keys, and what was asked of the service because of them.
    fn press(c: &mut Control, v: &View, keys: &[u8]) -> (bool, Vec<(Action, u64)>) {
        let mut done = Vec::new();
        let p = v.picture(&config(), 80, false, c.chosen);
        let go_on = c.press(keys, &v.state, &p, 10, &mut |a, r| {
            done.push((a, r.id));
            "did it".into()
        });
        (go_on, done)
    }

    #[test]
    fn only_y_after_the_question_stops_or_kills() {
        let (v, mut c) = (view(), Control::default());
        assert_eq!(press(&mut c, &v, b"x"), (true, vec![]));
        assert!(c.said.as_ref().unwrap().starts_with("First choose"));
        assert_eq!(press(&mut c, &v, b"\x1b[Bx"), (true, vec![]));
        let foot = |c: &Control, width| c.foot(&v.state, false, width, (0, 0));
        assert_eq!(foot(&c, 100), "Kill sweep of agent:1 for good, with 1 item running and 2 items waiting? y/n");
        assert!(foot(&c, 20).ends_with(" y/n"), "{}", foot(&c, 20));
        for other in [&b"n"[..], b"x", b"\r", b"Y", b"\x1b", b"\x1b[A"] {
            c.asked = Some((Action::Kill, 1));
            assert_eq!(press(&mut c, &v, other), (true, vec![]), "{other:?}");
            assert!(c.asked.is_none() && c.said.as_ref().unwrap().starts_with("Nothing was done"));
        }
        // A y that comes later is no answer.
        assert_eq!(press(&mut c, &v, b"y"), (true, vec![]));
        assert_eq!(press(&mut c, &v, b"xy"), (true, vec![(Action::Kill, 1)]));
        assert_eq!(foot(&c, 100), "did it");
        assert_eq!(press(&mut c, &v, b"sy"), (true, vec![(Action::Stop, 1)]));
        assert_eq!(press(&mut c, &v, b"r"), (true, vec![]), "it is not stopped");
        assert_eq!(press(&mut c, &v, b"x\x03"), (false, vec![]));
    }

    #[test]
    fn a_waiting_run_tells_its_need_and_can_be_promoted() {
        let mut v = View { now: 200.0, ..View::default() };
        v.add(&(JOURNAL.lines().next().unwrap().replace("cpus=2", "cpus=2\tmemory=5368709120") + "\n")).unwrap();
        let text = |v: &mut View, why: &str| {
            v.read_status(&Message::new("status").with("run", format!("sweep project=/p/one state=waiting waiting_for={why} by=agent:1")));
            v.picture(&config(), 120, false, Some(1)).body[0].clone()
        };
        assert!(text(&mut v, "memory").ends_with(" waits for 5.0 GiB memory"));
        assert!(text(&mut v, "memory_used_by_programs_outside_Batchli").ends_with(" 5.0 GiB memory used by programs outside Batchli"));
        assert!(text(&mut v, "cpus").ends_with(" waits for 2 threads"));
        assert!(text(&mut v, "a_large_job").ends_with(" waits for a large job"));
        let mut c = Control::default();
        assert_eq!(press(&mut c, &v, b"jp"), (true, vec![(Action::Promote, 1)]));
        v.add("0\tpromoted\trun=1\ton=1\tby=human\ttime=160\n").unwrap();
        assert!(text(&mut v, "memory").ends_with(" next: waits for 5.0 GiB memory"));
        press(&mut c, &v, b"?");
        assert!(c.foot(&v.state, false, 100, (0, 0)).contains("p not next"));
        assert_eq!(press(&mut c, &v, b"p"), (true, vec![(Action::Demote, 1)]));
    }

    #[test]
    fn what_ended_meanwhile_is_left_alone() {
        let (mut v, mut c) = (view(), Control::default());
        press(&mut c, &v, b"js");
        v.add("0\theld\trun=1\tkill=1\tby=human\treason=\ttime=160\n").unwrap();
        assert_eq!(press(&mut c, &v, b"y"), (true, vec![]));
        assert_eq!(c.said.as_deref(), Some("Nothing was done: it has ended"));
    }

    #[test]
    fn actions_fit_the_state() {
        let mut v = view();
        let can = |v: &View| -> String {
            Action::ALL.iter().filter(|a| a.1.possible(&v.state.runs[&1])).map(|a| a.0 as char).collect()
        };
        let end = "0\tended\trun=1\tindex=1\tattempt=1\ttime=150\tcause=error\tcode=1\tpeak=5\telapsed=50\tcpu=9\tprogress=0\tmost=9\n";
        assert_eq!(can(&v), "psx");
        v.add("0\theld\trun=1\tkill=0\tby=human\treason=\ttime=160\n").unwrap();
        assert_eq!(can(&v), "x", "it is still stopping");
        v.add(end).unwrap();
        assert_eq!(can(&v), "rx");
        let mut c = Control { chosen: Some(1), ..Control::default() };
        assert_eq!(press(&mut c, &v, b"r"), (true, vec![(Action::Resume, 1)]));
        v.add("0\tresumed\trun=1\tby=human\ttime=161\n").unwrap();
        assert_eq!(can(&v), "psfx", "an item has failed");
        v.add("0\theld\trun=1\tkill=1\tby=human\treason=\ttime=162\n").unwrap();
        assert_eq!(can(&v), "");
    }

    #[test]
    fn keys_choose_and_the_chosen_run_stays_visible() {
        assert_eq!(key(b"\x1b[6~q"), (&b"\x1b[6~"[..], &b"q"[..]));
        assert_eq!(key(b"\x1b"), (&b"\x1b"[..], &b""[..]));
        assert_eq!(key(b"\x1b[1;5A"), (&b"\x1b[1;5A"[..], &b""[..]), "the A of a longer sequence is no key");
        let mut v = view();
        for run in 2..=20 {
            let line = JOURNAL.lines().next().unwrap().replace("run=1", &format!("run={run}")).replace("sweep", &format!("n{run}"));
            v.add(&(line + "\n")).unwrap();
        }
        let mut c = Control::default();
        for (keys, chosen) in [(&b"j"[..], 1), (b"\x1b[B\x1b[B", 3), (b"k", 2), (b"G", 20), (b"j", 20), (b"\x1b[H", 1), (b"\x1b[6~", 3), (b"\x1b[5~", 1)] {
            assert_eq!(press(&mut c, &v, keys), (true, vec![]));
            assert_eq!(c.chosen, Some(chosen), "{keys:?}");
        }
        let mut first = 0;
        for keys in [&b"G"[..], b"k", b"g", b" ", b"j", b"j", b"j", b"\x1b[5~"] {
            press(&mut c, &v, keys);
            for height in [1, 6, 9, 24] {
                let p = v.picture(&config(), 80, false, c.chosen);
                let lines = compose(p, height, &mut first, &c, &v.state, false, 80);
                assert_eq!(lines.len(), height, "never more lines than the window has");
                assert!(height < 9 || lines.iter().any(|l| l.starts_with('▶')), "{height}: {lines:#?}");
            }
        }
        assert_eq!(press(&mut c, &v, b"\x1b").0 as u8 + u8::from(c.chosen.is_none()), 2, "escape drops the choice first");
        for quit in [&b"\x1b"[..], b"q", b"\x03"] {
            assert!(!press(&mut c, &v, quit).0);
        }
        // An empty queue has nothing to choose.
        assert_eq!(press(&mut Control::default(), &View::default(), b"jG \x1b[5~xy"), (true, vec![]));
    }
}
