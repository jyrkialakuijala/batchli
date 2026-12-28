//! The command line client.

use crate::files::tail;
use crate::server::{receive, socket, MAX_REQUEST};
use batchli_core::arguments::{parse, Command, Run};
use batchli_core::event::{push_limits, push_template, COLUMN};
use batchli_core::items::{expand, quote, Item};
use batchli_core::message::{printable, Message};
use std::ffi::OsString;
use std::io::{IsTerminal, Read, Seek, SeekFrom, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The documentation for agents is the help text, so the two cannot differ.
const HELP: &str = include_str!("../../../CLIENT.md");
/// Variables that travel with a job. Others may be secrets and need --env.
const VARIABLES: [&str; 14] = [
    "PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LANGUAGE", "TZ", "LD_LIBRARY_PATH", "PYTHONPATH", "VIRTUAL_ENV",
    "CONDA_PREFIX", "CUDA_VISIBLE_DEVICES", "XDG_RUNTIME_DIR",
];
/// What `logs` reads of each file, and what it shows. The path is given for those who need more.
const LOG_READ: u64 = 1 << 18;
const LOG_SHOWN: usize = 4096;

/// The exit codes besides those of the program: what `batchli` itself could not do, and wrong use.
const FAILED: i32 = 1;
const USAGE: i32 = 2;
/// As `timeout` does.
const TIME_LIMIT: i32 = 124;
/// `wait` lost the service, so it does not know how the run is doing. As EX_UNAVAILABLE in sysexits.h.
const UNREACHABLE: i32 = 69;
/// How long `wait` tries to reach the service again, in seconds. A restart takes less.
const PATIENCE: f64 = 60.0;

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
extern "C" fn interrupt(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

pub fn main(words: Vec<OsString>) -> i32 {
    // A reader that closes early, such as `head`, ends the client quietly.
    // SAFETY: this restores the default action of a signal.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let words: Result<Vec<String>, _> = words.into_iter().map(OsString::into_string).collect();
    let Ok(words) = words else {
        return refuse("an argument is not UTF-8", "Give file names in a list with -a FILE, in UTF-8");
    };
    let command = match parse(&words) {
        Ok(command) => command,
        Err(r) => {
            tell_mistake(&r.problem);
            return refuse(&r.problem, &r.hint);
        }
    };
    match carry_out(command) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("problem={}", printable(&e, false));
            FAILED
        }
    }
}

fn refuse(problem: &str, hint: &str) -> i32 {
    eprintln!("problem={}\nhint={}", printable(problem, false), printable(hint, false));
    USAGE
}

/// Let the statistics know which form of a command was expected. Without the service, or when it is busy, nothing happens.
fn tell_mistake(problem: &str) {
    let (Ok(path), Ok(c)) = (socket(), caller()) else { return };
    if let Ok(mut stream) = UnixStream::connect(path) {
        let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
        let _ = stream.write_all(Message::new("mistake").with("submitter", c.submitter).with("problem", problem).encode().as_bytes());
    }
}

struct Caller {
    directory: String,
    project: String,
    submitter: String,
}

/// The nearest folder above that is a repository, or the directory itself.
pub fn project_of(directory: &Path) -> PathBuf {
    directory.ancestors().find(|d| d.join(".git").exists()).unwrap_or(directory).to_path_buf()
}

/// Agents name themselves through their session. Only a terminal without an agent is a human.
pub fn submitter(get: &dyn Fn(&str) -> Option<String>, terminal: bool) -> String {
    let session = ["BATCHLI_SUBMITTER", "CLAUDE_CODE_SESSION_ID", "CLAUDE_SESSION_ID"].iter().find_map(|k| get(k)).filter(|s| !s.is_empty());
    match session {
        Some(s) => {
            let s: String = s.chars().filter(|c| c.is_ascii_alphanumeric() || "-_:.".contains(*c)).take(64).collect();
            if s.starts_with("agent:") || s == "human" { s } else { format!("agent:{s}") }
        }
        None if terminal && get("CLAUDECODE").is_none() => "human".into(),
        None => "agent:unknown".into(),
    }
}

fn caller() -> Result<Caller, String> {
    let directory = std::env::current_dir().map_err(|e| format!("the current directory: {e}"))?;
    let text = |p: &Path| p.to_str().map(str::to_string).ok_or("the path of this directory is not UTF-8");
    let terminal = std::io::stdin().is_terminal() || std::io::stderr().is_terminal();
    Ok(Caller {
        project: text(&project_of(&directory))?,
        directory: text(&directory)?,
        submitter: submitter(&|k| std::env::var(k).ok(), terminal),
    })
}

/// Why there is no reply.
#[derive(Debug, PartialEq)]
enum Failure {
    /// The service is away or went away, perhaps only for a restart.
    Lost(String),
    /// Another attempt would end in the same way.
    Final(String),
}

fn ask(m: &Message) -> Result<Message, String> {
    exchange(m).map_err(|e| match e {
        Failure::Lost(problem) | Failure::Final(problem) => problem,
    })
}

fn exchange(m: &Message) -> Result<Message, Failure> {
    let path = socket().map_err(Failure::Final)?;
    let mut stream = UnixStream::connect(&path).map_err(|e| {
        Failure::Lost(format!("the service does not answer ({e}). Nothing was started. See: systemctl --user status batchlid"))
    })?;
    let text = m.encode();
    if text.len() as u64 > MAX_REQUEST {
        let size = text.len();
        return Err(Failure::Final(format!(
            "this request has {size} bytes, and the service takes at most {MAX_REQUEST}. Nothing was started. Give fewer or shorter items"
        )));
    }
    stream.write_all(text.as_bytes()).map_err(|e| Failure::Lost(format!("the service closed the connection: {e}")))?;
    receive(&stream).map_err(|e| Failure::Lost(format!("the service ended the connection: {e}. See: batchli status")))
}

/// What `wait` needs from the outside, so that tests can play a restart.
trait Outside {
    fn exchange(&mut self, m: &Message) -> Result<Message, Failure>;
    /// Seconds since some moment. Never goes back.
    fn now(&self) -> f64;
    fn sleep(&mut self, seconds: f64);
}

struct Real(Instant);

impl Outside for Real {
    fn exchange(&mut self, m: &Message) -> Result<Message, Failure> {
        exchange(m)
    }
    fn now(&self) -> f64 {
        self.0.elapsed().as_secs_f64()
    }
    fn sleep(&mut self, seconds: f64) {
        std::thread::sleep(Duration::from_secs_f64(seconds));
    }
}

/// Ask, and ask again while the service is away, for at most `PATIENCE` and not after the deadline. Only for requests that
/// change nothing. The request is made anew each time, because less of its time is left.
fn ask_patiently(outside: &mut dyn Outside, deadline: Option<f64>, request: &dyn Fn(f64) -> Message) -> Result<Message, Failure> {
    let mut lost_at = None;
    loop {
        let start = outside.now();
        let problem = match outside.exchange(&request(start)) {
            Err(Failure::Lost(problem)) => problem,
            other => return other,
        };
        let now = outside.now();
        // A connection that has lasted for long was a good one, and its end begins a new outage.
        let since = lost_at.filter(|_| now - start < PATIENCE).unwrap_or(now);
        lost_at = Some(since);
        let left = deadline.unwrap_or(f64::INFINITY).min(since + PATIENCE) - now;
        if left <= 0.0 {
            return Err(Failure::Lost(problem));
        }
        outside.sleep(left.min(0.5));
    }
}

/// `named` says which run by its name. A restart of the service does not end the wait, nor its time limit.
fn wait(outside: &mut dyn Outside, named: &Message, count: Option<u64>, timeout: Option<f64>) -> Result<Message, Failure> {
    let deadline = timeout.map(|t| outside.now() + t);
    let of = |verb: &str| Message { verb: verb.into(), fields: named.fields.clone() };
    // After a restart the name may belong to a newer version, so the number of the run is needed from the start.
    let found = ask_patiently(outside, deadline, &|_| of("find"))?;
    // An older service, not restarted since an update, does not know this request. Then the name has to do.
    if found.verb == "error" && found.get("error") != Some("bad_request") {
        return Ok(found);
    }
    ask_patiently(outside, deadline, &|now| {
        let mut m = of("wait");
        m.push_some("run", found.get("run"));
        m.push_some("count", count);
        m.push_some("timeout", deadline.map(|d| (d - now).max(0.0)));
        m
    })
}

/// Print a reply. Its lines are for agents and people alike.
fn show(m: &Message) -> i32 {
    if m.verb == "error" {
        for (k, v) in &m.fields {
            eprintln!("{k}={}", printable(v, false));
        }
        return FAILED;
    }
    let mut out = String::new();
    for (k, v) in &m.fields {
        out += &format!("{k}={}\n", printable(v, false));
    }
    print!("{out}");
    0
}

/// The exit code of `wait`, so that `batchli wait x && ./next` does the right thing.
fn wait_code(m: &Message) -> i32 {
    if m.verb == "error" {
        FAILED
    } else if m.get("time_limit_reached").is_some() {
        TIME_LIMIT
    } else if m.get("count_reached").is_some() || m.get("state") == Some("done") {
        0
    } else {
        FAILED
    }
}

fn carry_out(command: Command) -> Result<i32, String> {
    let inside = std::env::var_os("BATCHLI_JOB").is_some();
    if inside && matches!(command, Command::Run(_) | Command::Wait { .. } | Command::Rerun { .. }) {
        return Ok(refuse(
            "a program that runs under Batchli cannot start or wait for other work: all places could fill with waiting jobs",
            "Let the caller submit the next step, for example with: batchli run --after NAME ./next",
        ));
    }
    let named = |verb: &str, name: &str| -> Result<Message, String> {
        let c = caller()?;
        let m = Message::new(verb).with("name", name).with("project", c.project).with("submitter", c.submitter);
        Ok(m.with("directory", c.directory))
    };
    let forced = |m: Message, force: bool| if force { m.with("force", 1) } else { m };
    let m = match command {
        Command::Help => {
            print!("{HELP}");
            return Ok(0);
        }
        Command::Version => {
            println!("batchli {}", env!("CARGO_PKG_VERSION"));
            return Ok(0);
        }
        Command::Report { pairs } => return report(&pairs),
        Command::Statistics { days } => {
            print!("{}", crate::summary::of(&crate::server::root()?, days)?);
            return Ok(0);
        }
        Command::Run(run) => return submit(*run),
        Command::Logs { name, item } => {
            let mut m = named("logs", &name)?;
            m.push_some("item", item);
            return logs(&ask(&m)?);
        }
        Command::Wait { name, count, timeout } => {
            return match wait(&mut Real(Instant::now()), &named("wait", &name)?, count, timeout) {
                Ok(reply) => {
                    show(&reply);
                    Ok(wait_code(&reply))
                }
                Err(Failure::Final(problem)) => Err(problem),
                Err(Failure::Lost(problem)) => {
                    let problem = format!("the state of {name} is unknown, because the service stayed away. {problem}");
                    let hint = format!("Work that was running goes on. When the service is back: batchli wait {name}");
                    eprintln!("problem={}\nhint={}", printable(&problem, false), printable(&hint, false));
                    Ok(UNREACHABLE)
                }
            };
        }
        Command::Status => Message::new("status"),
        Command::Results { name } => named("results", &name)?,
        Command::Stop { name, reason, force } => {
            let mut m = forced(named("stop", &name)?, force);
            m.push_some("reason", reason);
            m
        }
        Command::Kill { name, reason, force } => {
            let mut m = forced(named("kill", &name)?, force);
            m.push_some("reason", reason);
            m
        }
        Command::Resume { name, force } => forced(named("resume", &name)?, force),
        Command::Promote { name, undo } => named("promote", &name)?.with("on", u8::from(!undo)),
        Command::Retry { name, force, environment } => with_secrets(forced(named("retry", &name)?, force), &environment)?,
        Command::Update { name, program, force } => forced(named("update", &name)?.with("program", program), force),
        Command::Delete { name, old, force } => {
            let mut m = forced(named("delete", &name)?, force);
            m.push_some("old", old.then_some(1));
            m
        }
        Command::Rerun { name, program, environment } => {
            let mut m = with_secrets(named("rerun", &name)?, &environment)?;
            m.push_some("program", program);
            m
        }
    };
    Ok(show(&ask(&m)?))
}

fn report(pairs: &[(String, String)]) -> Result<i32, String> {
    let words: Vec<String> = pairs.iter().map(|(k, v)| format!("{k}={}", v.replace(' ', "%20"))).collect();
    let line = format!("@batchli {}\n", words.join(" "));
    if line.contains(['\r']) || line.matches('\n').count() > 1 {
        return Ok(refuse("a value contains a line break", "Write it to a file in \"$BATCHLI_OUTPUT_DIR\""));
    }
    if line.len() > 4096 {
        return Ok(refuse("a report has at most 4096 bytes", "Write long results to a file in \"$BATCHLI_OUTPUT_DIR\""));
    }
    match std::env::var_os("BATCHLI_REPORTS") {
        // One write in append mode, so that processes of one job cannot mix their lines.
        Some(path) => std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| f.write_all(line.as_bytes()))
            .map_err(|e| format!("{}: {e}", Path::new(&path).display()))?,
        // Without the service the report is just text.
        None => eprint!("{line}"),
    }
    Ok(0)
}

fn items_of(run: &Run, input: &mut dyn Read) -> Result<Vec<Item>, String> {
    if run.sources.is_empty() {
        return Ok(Vec::new());
    }
    let mut read = |path: &str| {
        let mut bytes = Vec::new();
        if path == "-" {
            input.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        } else {
            bytes = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
        }
        String::from_utf8(bytes).map_err(|_| format!("{path} is not UTF-8 text"))
    };
    let items = expand(&run.sources, run.separator.as_deref(), &mut read)?;
    if items.iter().any(|i| i.columns.iter().any(|c| c.contains([COLUMN, '\0']))) {
        return Err("an item contains a control character that cannot be passed on".into());
    }
    Ok(items)
}

type Variables = Vec<(String, String)>;

/// The usual variables, and those named with `--env`. The service keeps the second kind as secrets.
fn environment(extra: &[String], get: &dyn Fn(&str) -> Option<String>) -> Result<(Variables, Variables), String> {
    let (mut out, mut secrets) = (Variables::new(), Variables::new());
    let locale = ["LC_ALL", "LC_CTYPE", "LC_NUMERIC"];
    for name in VARIABLES.iter().chain(&locale) {
        if let Some(value) = get(name) {
            out.push((name.to_string(), value));
        }
    }
    for e in extra {
        let (name, value) = match e.split_once('=') {
            Some((name, value)) => (name, value.to_string()),
            None => (e.as_str(), get(e).ok_or_else(|| format!("--env {e}: this variable is not set here"))?),
        };
        let usual = VARIABLES.iter().chain(&locale).any(|v| *v == name);
        let list = if usual { &mut out } else { &mut secrets };
        list.retain(|(k, _)| k != name);
        list.push((name.to_string(), value));
    }
    Ok((out, secrets))
}

/// Add the values of `--env` to a request about an existing run.
fn with_secrets(mut m: Message, extra: &[String]) -> Result<Message, String> {
    // The run keeps its usual variables, so only what was named counts here.
    let (_, secrets) = environment(extra, &|k| std::env::var(k).ok())?;
    secrets.iter().for_each(|(k, v)| m.push("secret", format!("{k}={v}")));
    Ok(m)
}

fn submit(run: Run) -> Result<i32, String> {
    let items = items_of(&run, &mut std::io::stdin())?;
    if run.dry_run {
        let mut out = String::new();
        let commands = if items.is_empty() {
            vec![run.template.plain()]
        } else {
            items.iter().enumerate().map(|(i, item)| run.template.fill(item, i + 1)).collect::<Result<_, _>>()?
        };
        for words in commands {
            // A shell line is shown as the line itself, as GNU parallel does.
            let line = if run.template.is_shell() { words[2].clone() } else { words.iter().map(|w| quote(w)).collect::<Vec<_>>().join(" ") };
            out += &printable(&line, false);
            out.push('\n');
        }
        print!("{out}");
        return Ok(0);
    }
    for file in &run.send {
        std::fs::metadata(file).map_err(|e| format!("--send {file}: {e}"))?;
        eprintln!("batchli: --send {file} has no effect yet, because all jobs run on this computer");
    }
    let c = caller()?;
    let mut m = Message::new("run").with("project", c.project).with("directory", c.directory).with("submitter", c.submitter);
    m.push_some("name", run.name.as_ref());
    push_template(&mut m, &run.template);
    push_limits(&mut m, &run.limits);
    run.after.iter().for_each(|a| m.push("after", a));
    let (usual, secrets) = environment(&run.environment, &|k| std::env::var(k).ok())?;
    usual.iter().for_each(|(k, v)| m.push("env", format!("{k}={v}")));
    secrets.iter().for_each(|(k, v)| m.push("secret", format!("{k}={v}")));
    items.iter().for_each(|i| m.push("item", i.columns.join(&COLUMN.to_string())));
    let reply = ask(&m)?;
    if reply.verb == "error" || !items.is_empty() || run.detach || !run.after.is_empty() {
        return Ok(show(&reply));
    }
    follow(&reply)
}

/// Copies what was added to a file since the last time.
struct Follower {
    path: PathBuf,
    position: u64,
}

impl Follower {
    fn copy(&mut self, out: &mut dyn Write) {
        let Ok(mut file) = std::fs::File::open(&self.path) else { return };
        if file.seek(SeekFrom::Start(self.position)).is_ok() {
            self.position += std::io::copy(&mut file, out).unwrap_or(0);
            let _ = out.flush();
        }
    }
}

/// A single command behaves like the command itself: the same output and the same exit code.
fn follow(submitted: &Message) -> Result<i32, String> {
    let name = submitted.need("name")?;
    let run = submitted.need("run")?;
    let attached = if submitted.get("attached").is_some() { ", which was already running" } else { "" };
    eprintln!("batchli: {name}{attached}. If this call ends, the work goes on; then: batchli wait {name}");
    if let Some(notice) = submitted.get("notice") {
        eprintln!("batchli: {}", printable(notice, false));
    }
    let terminal = std::io::stdin().is_terminal();
    if terminal {
        // Ctrl-C at a terminal stops the job. Any other end of this client leaves it alone.
        // SAFETY: the handler only stores to an atomic variable.
        unsafe {
            libc::signal(libc::SIGINT, interrupt as extern "C" fn(libc::c_int) as libc::sighandler_t);
        }
    }
    let (mut files, mut folder, mut told) = (Vec::new(), String::new(), String::new());
    let mut stopping = false;
    loop {
        let look = ask(&Message::new("look").with("run", run))?;
        if look.verb == "error" {
            return Ok(show(&look));
        }
        let now = look.get("folder").unwrap_or("");
        if now != folder {
            // Another attempt has its own files.
            copy_all(&mut files);
            folder = now.to_string();
            files = ["stdout", "stderr"].map(|f| Follower { path: Path::new(now).join(f), position: 0 }).into();
        }
        copy_all(&mut files);
        let waiting = look.get("waiting_for").unwrap_or("");
        if waiting != told && !waiting.is_empty() {
            eprintln!("batchli: waiting for {waiting}");
        }
        told = waiting.to_string();
        if look.get("ended") == Some("1") {
            return Ok(finish(name, &look));
        }
        if INTERRUPTED.load(Ordering::Relaxed) && !stopping {
            stopping = true;
            let c = caller()?;
            // By now the name may belong to a newer version.
            let stop = Message::new("stop").with("name", name).with("run", run).with("project", c.project).with("submitter", c.submitter);
            show(&ask(&stop.with("reason", "Ctrl-C"))?);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn copy_all(files: &mut [Follower]) {
    if let [out, err] = files {
        out.copy(&mut std::io::stdout());
        err.copy(&mut std::io::stderr());
    }
}

fn finish(name: &str, look: &Message) -> i32 {
    let cause = look.get("cause").unwrap_or("");
    let code = look.get("exit").and_then(|c| c.parse().ok());
    match (cause, look.get("state")) {
        ("ok", _) => return 0,
        ("error", _) => {
            if let Some(signal) = look.get("signal") {
                eprintln!("batchli: {name} was ended by {signal}");
            }
        }
        ("memory_cap", _) => eprintln!(
            "batchli: {name} was ended because it reached its memory cap. It may have done part of its work. If it can \
             safely run again: batchli run --retries 3 ..., or give it more with --mem"
        ),
        // The state tells who ended it.
        ("" | "on_request", state) => eprintln!("batchli: {name} did not finish: {}", state.unwrap_or("")),
        (cause, _) => eprintln!("batchli: {name} did not finish: {cause}"),
    }
    match code {
        Some(code) if code != 0 => code,
        _ => FAILED,
    }
}

/// Shorten program output for a reader who pays for every word: of a line that was overwritten, as by a progress bar, only
/// the last state, repeated lines once, and at most the last `most` bytes in whole lines. If the text is only the end of a
/// file (`cut`), the counts of repeated lines say so.
fn compact(text: &str, most: usize, cut: bool) -> String {
    let part = if cut { format!(" in the last {LOG_READ} bytes") } else { String::new() };
    let mut lines: Vec<(String, usize)> = Vec::new();
    for line in text.lines() {
        let line = printable(line.trim_end_matches('\r').rsplit('\r').next().unwrap_or(""), false);
        match lines.last_mut() {
            Some((last, count)) if *last == line => *count += 1,
            _ => lines.push((line, 1)),
        }
    }
    let mut out: Vec<String> = Vec::new();
    let mut size = 0;
    for (line, count) in lines.into_iter().rev() {
        let mut line = if count > 1 { format!("{line}  [{count} times{part}]\n") } else { line + "\n" };
        if out.is_empty() && line.len() > most {
            // One endless line: its end is better than nothing.
            let start = (line.len() - most..line.len()).find(|&i| line.is_char_boundary(i)).unwrap_or(0);
            line = line.split_off(start);
        }
        size += line.len();
        if size > most {
            break;
        }
        out.push(line);
    }
    out.reverse();
    out.concat()
}

fn logs(m: &Message) -> Result<i32, String> {
    let Some(folder) = m.get("folder").map(Path::new).filter(|_| m.verb != "error") else {
        return Ok(show(m));
    };
    for name in ["stdout", "stderr"] {
        let path = folder.join(name);
        let Ok((text, cut)) = tail(&path, LOG_READ) else { continue };
        let size = std::fs::metadata(&path).map_or(0, |i| i.len());
        let shown = compact(&text, LOG_SHOWN, cut);
        if size > 0 {
            let part = if cut || text.len() > LOG_SHOWN { "the end of " } else { "" };
            print!("--- {name}: {part}{size} bytes in {}\n{shown}", path.display());
        }
    }
    println!("---");
    show(m);
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::testing::Folder;

    fn parsed(words: &[&str]) -> Run {
        match parse(&words.iter().map(|w| w.to_string()).collect::<Vec<_>>()).unwrap() {
            Command::Run(run) => *run,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_project_is_the_repository() {
        let f = Folder::new();
        let deep = f.0.join("a/b");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::create_dir(f.0.join("a/.git")).unwrap();
        assert_eq!(project_of(&deep), f.0.join("a"));
        assert_eq!(project_of(&f.0.join("a")), f.0.join("a"));
    }

    #[test]
    fn agents_and_humans_are_told_apart() {
        let none = |_: &str| None;
        assert_eq!(submitter(&none, true), "human");
        assert_eq!(submitter(&none, false), "agent:unknown");
        let claude = |k: &str| (k == "CLAUDECODE").then(|| "1".to_string());
        assert_eq!(submitter(&claude, true), "agent:unknown", "an agent with a terminal is not a human");
        let session = |k: &str| (k == "CLAUDE_CODE_SESSION_ID").then(|| "a-1\n=x".to_string());
        assert_eq!(submitter(&session, true), "agent:a-1x");
        let own = |k: &str| (k == "BATCHLI_SUBMITTER").then(|| "agent:7".to_string());
        assert_eq!(submitter(&own, false), "agent:7");
    }

    #[test]
    fn items_come_from_files_and_standard_input() {
        let f = Folder::new();
        let path = f.0.join("list");
        std::fs::write(&path, "a\nb c\n").unwrap();
        let run = parsed(&["run", "./g", "::::", path.to_str().unwrap(), "-"]);
        let items = items_of(&run, &mut "1\n2\n".as_bytes()).unwrap();
        assert_eq!(items.iter().map(Item::text).collect::<Vec<_>>(), ["a 1", "a 2", "b c 1", "b c 2"]);
        assert!(items_of(&parsed(&["run", "./g"]), &mut "".as_bytes()).unwrap().is_empty());
    }

    #[test]
    fn unusable_item_files_are_told() {
        let f = Folder::new();
        for (bytes, part) in [(&b"\xff\n"[..], "UTF-8"), (b"a\x1fb\n", "control character"), (b"", "empty")] {
            let path = f.0.join("list");
            std::fs::write(&path, bytes).unwrap();
            let e = items_of(&parsed(&["run", "./g", "-a", path.to_str().unwrap()][..2]), &mut "".as_bytes());
            assert!(e.unwrap().is_empty(), "no sources, no items");
            let e = items_of(&parsed(&["run", "-a", path.to_str().unwrap(), "./g"]), &mut "".as_bytes()).unwrap_err();
            assert!(e.contains(part), "{e}");
        }
        let e = items_of(&parsed(&["run", "-a", "/no/file", "./g"]), &mut "".as_bytes()).unwrap_err();
        assert!(e.contains("/no/file"));
    }

    #[test]
    fn output_is_shortened_for_agents() {
        assert_eq!(compact("a\nb\n", 100, false), "a\nb\n");
        assert_eq!(compact("", 100, false), "");
        assert_eq!(compact("1%\r2%\r100%\r\ndone", 100, false), "100%\ndone\n");
        assert_eq!(compact("w\nw\nw\nx\nw\n", 100, false), "w  [3 times]\nx\nw\n");
        assert_eq!(compact("first\nsecond\nthird\n", 13, false), "second\nthird\n", "whole lines from the end");
        assert_eq!(compact(&"ä".repeat(100), 10, false).chars().filter(|c| *c == 'ä').count(), 4);
        assert_eq!(compact("\x1b[31mred\n", 100, false), "\\x1b[31mred\n");
        assert_eq!(compact("w\nw\nx\n", 100, true), "w  [2 times in the last 262144 bytes]\nx\n");
        let many: String = (0..100_000).map(|i| format!("step {i}\n")).collect();
        let got = compact(&many, LOG_SHOWN, false);
        assert!(got.len() <= LOG_SHOWN && got.ends_with("step 99999\n"));
    }

    #[test]
    fn only_listed_variables_travel() {
        let get = |k: &str| match k {
            "PATH" => Some("/bin".to_string()),
            "SECRET" => Some("s".into()),
            _ => None,
        };
        assert_eq!(environment(&[], &get).unwrap(), (vec![("PATH".to_string(), "/bin".to_string())], vec![]));
        let (usual, secrets) = environment(&["SECRET".into(), "A=b=c".into(), "PATH=/x".into()], &get).unwrap();
        assert_eq!(usual, [("PATH".to_string(), "/x".to_string())]);
        assert_eq!(secrets, [("SECRET".to_string(), "s".to_string()), ("A".into(), "b=c".into())]);
        assert!(environment(&["NONE".into()], &get).is_err());
    }

    /// A service that is away at the given times, and a run that ends at `ends`.
    struct Played {
        now: f64,
        away: Vec<(f64, f64)>,
        ends: f64,
        old: bool,
        asked: Vec<Message>,
    }

    impl Outside for Played {
        fn exchange(&mut self, m: &Message) -> Result<Message, Failure> {
            if self.away.iter().any(|(from, to)| (*from..*to).contains(&self.now)) {
                return Err(Failure::Lost("away".into()));
            }
            self.asked.push(m.clone());
            if m.verb == "find" {
                let unknown = Message::new("error").with("error", "bad_request");
                return Ok(if self.old { unknown } else { Message::new("found").with("run", 7) });
            }
            let late = m.parse::<f64>("timeout").unwrap().map_or(f64::INFINITY, |t| self.now + t);
            let answer = late.min(self.ends).max(self.now);
            // The connection breaks when the service goes away.
            if let Some((from, _)) = self.away.iter().find(|(from, _)| (self.now..answer).contains(from)) {
                self.now = *from;
                return Err(Failure::Lost("ended".into()));
            }
            self.now = answer;
            let m = Message::new("results");
            Ok(if answer < self.ends { m.with("time_limit_reached", 1) } else { m.with("state", "done") })
        }
        fn now(&self) -> f64 {
            self.now
        }
        fn sleep(&mut self, seconds: f64) {
            self.now += seconds;
        }
    }

    fn played(away: &[(f64, f64)], ends: f64, timeout: Option<f64>) -> (Played, Result<i32, Failure>) {
        let mut p = Played { now: 0.0, away: away.to_vec(), ends, old: false, asked: Vec::new() };
        let code = wait(&mut p, &Message::new("wait").with("name", "x"), Some(3), timeout).map(|m| wait_code(&m));
        (p, code)
    }

    #[test]
    fn wait_goes_on_after_a_restart() {
        let (p, code) = played(&[(100.0, 103.0)], 500.0, None);
        assert_eq!((code, p.now), (Ok(0), 500.0));
        let waits: Vec<_> = p.asked.iter().filter(|m| m.verb == "wait").collect();
        assert_eq!(waits.len(), 2);
        assert!(waits.iter().all(|m| m.get("run") == Some("7") && m.get("count") == Some("3") && m.get("name") == Some("x")));
        // Also when it is away at the start, and each time it goes away again.
        let (p, code) = played(&[(0.0, 50.0), (200.0, 250.0), (400.0, 450.0)], 500.0, None);
        assert_eq!((code, p.now), (Ok(0), 500.0));
    }

    #[test]
    fn the_time_limit_of_wait_includes_restarts() {
        let (p, code) = played(&[(100.0, 103.0)], 500.0, Some(200.0));
        assert_eq!((code, p.now), (Ok(TIME_LIMIT), 200.0));
        let (p, code) = played(&[(100.0, 1000.0)], 500.0, Some(110.0));
        assert_eq!((code, p.now), (Err(Failure::Lost("away".into())), 110.0));
    }

    #[test]
    fn wait_gives_up_when_the_service_stays_away() {
        let (p, code) = played(&[(100.0, 1000.0)], 500.0, None);
        assert_eq!((code, p.now), (Err(Failure::Lost("away".into())), 100.0 + PATIENCE));
    }

    #[test]
    fn wait_works_with_a_service_from_before_the_update() {
        let mut p = Played { now: 0.0, away: Vec::new(), ends: 5.0, old: true, asked: Vec::new() };
        assert_eq!(wait(&mut p, &Message::new("wait").with("name", "x"), None, None).unwrap().get("state"), Some("done"));
        assert_eq!(p.asked[1].get("run"), None);
    }

    #[test]
    fn exit_codes_of_wait() {
        let m = |k: &str, v: &str| Message::new("results").with(k, v);
        assert_eq!(wait_code(&m("state", "done")), 0);
        assert_eq!(wait_code(&m("count_reached", "1").with("state", "running")), 0);
        assert_eq!(wait_code(&m("time_limit_reached", "1").with("state", "running")), TIME_LIMIT);
        for state in ["failed", "killed with batchli kill by human", "stopped", "waiting"] {
            assert_eq!(wait_code(&m("state", state)), FAILED);
        }
        assert_eq!(wait_code(&Message::new("error")), FAILED);
    }

    #[test]
    fn exit_codes_of_a_single_command() {
        let look = |cause: &str, exit: &str| Message::new("look").with("cause", cause).with("exit", exit).with("state", "failed");
        assert_eq!(finish("x", &look("ok", "0")), 0);
        assert_eq!(finish("x", &look("error", "7")), 7);
        assert_eq!(finish("x", &Message::new("look").with("cause", "memory_cap")), FAILED);
        assert_eq!(finish("x", &Message::new("look").with("state", "killed with batchli kill by human")), FAILED);
    }

    #[test]
    fn following_a_file_copies_only_what_is_new() {
        let f = Folder::new();
        let path = f.0.join("log");
        let mut follower = Follower { path: path.clone(), position: 0 };
        let mut out = Vec::new();
        follower.copy(&mut out);
        std::fs::write(&path, "one\n").unwrap();
        follower.copy(&mut out);
        follower.copy(&mut out);
        std::fs::write(&path, "one\ntwo\n").unwrap();
        follower.copy(&mut out);
        assert_eq!(out, b"one\ntwo\n");
    }

    #[test]
    fn the_help_text_is_the_documentation() {
        for word in ["batchli run", "batchli wait", "$BATCHLI_OUTPUT_DIR", "--retries", "next="] {
            assert!(HELP.contains(word), "{word}");
        }
    }

    /// Every command in the documentation must be one that the client accepts.
    #[test]
    fn the_documentation_is_correct() {
        let shell_words = |line: &str| -> Vec<String> {
            let line = line.split("  #").next().unwrap_or("");
            let (mut words, mut word, mut quoted) = (Vec::new(), String::new(), false);
            for c in line.chars().chain([' ']) {
                match c {
                    '\'' => quoted = !quoted,
                    ' ' if !quoted => {
                        if !word.is_empty() {
                            words.push(std::mem::take(&mut word));
                        }
                    }
                    c => word.push(c),
                }
            }
            words
        };
        let mut count = 0;
        for line in HELP.lines().filter_map(|l| l.strip_prefix("batchli ")) {
            parse(&shell_words(line)).unwrap_or_else(|e| panic!("{line}: {e:?}"));
            count += 1;
        }
        assert!(count >= 6, "{count}");
        for line in [
            "logs NAME ITEM", "stop NAME", "resume NAME", "kill NAME", "retry NAME --failed", "update NAME --program ./prog",
            "rerun NAME --program ./prog2", "run --after NAME ./x", "run --dry-run ./x", "status",
        ] {
            let command = line.replace(" ./x", "");
            assert!(HELP.contains(&command), "{command}");
            parse(&shell_words(line)).unwrap();
        }
    }
}
