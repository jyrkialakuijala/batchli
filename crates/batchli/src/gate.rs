//! A gate before an AI model on another computer. Agent programs such as Pi send their queries to this address instead of the
//! model's, and need not know more. The gate passes on so many at once, and so much context, as the model has room for. The
//! rest waits here, where everybody gets a turn.
//!
//! Only single queries are limited, never sessions: an agent that thinks or runs a tool takes no room. The gate looks at
//! what it needs to count and passes everything on as it is, also the key.

use crate::client::{project_of, submitter};
use crate::computer;
use crate::json;
use crate::log::{tell, Level};
use batchli_core::schedule::Config;
use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const MAX_HEAD: usize = 1 << 16;
const MAX_BODY: usize = 1 << 28;
/// What the end of an answer is searched for the count of its tokens.
const TAIL: usize = 1 << 13;
/// The names of the longest answer that a query allows, in tokens.
const LONGEST: [&str; 4] = ["max_tokens", "max_completion_tokens", "max_output_tokens", "n_predict"];
/// So long a client hears nothing before it gets a sign of life. Many give up after some minutes.
const SILENCE: Duration = Duration::from_secs(15);
/// After so long a silence of the model the gate asks whether it is still there, and again after the same time.
const ASK: Duration = Duration::from_secs(30);
/// So many questions in a row without an answer mean that it is not.
const MISSED: u32 = 3;
/// Longer than this no query is silent, whatever the model says about itself.
const LONGEST_SILENCE: Duration = Duration::from_secs(3600);
/// Bytes of a query for each token, before any answer has told the true number. It rather counts too many tokens.
const BYTES_PER_TOKEN: f64 = 3.0;
/// The part that each answer has in the learned value.
const LEARN: f64 = 0.1;
/// More groups than this are forgotten: they only decide who is next.
const GROUPS: usize = 1000;
/// Requests that make the model work. All others, such as the list of models, pass at once.
const WORK: [&str; 8] = ["completion", "completions", "messages", "responses", "embeddings", "embedding", "infill", "systemone"];

/// For whom a query is.
#[derive(Clone, Debug, Default, PartialEq)]
struct Who {
    pid: i32,
    project: String,
    submitter: String,
    /// The run of the queue that it belongs to, if any.
    run: String,
}

impl Who {
    /// Those who take turns: the runs of the queue, and the people and agents who ask directly.
    fn group(&self) -> String {
        format!("{}\n{}\n{}", self.project, self.submitter, self.run)
    }
}

#[derive(Clone, Debug)]
struct Query {
    id: u64,
    who: Who,
    since: f64,
    prompt: u64,
    /// The longest answer that it allows, or nothing if it sets no limit.
    longest: Option<u64>,
    answer: u64,
}

impl Query {
    /// The room that it may need until its end. A model whose context is full may end the queries of all, so nothing is
    /// lent here: without a limit of its own, a query needs everything.
    fn context(&self, all: u64) -> u64 {
        let most = self.longest.map_or(all, |l| self.prompt.saturating_add(l));
        let now = self.prompt + self.answer;
        if all == 0 { now } else { most.min(all).max(now) }
    }

    fn line(&self, state: &str, all: u64, now: f64) -> String {
        let run = if self.who.run.is_empty() { String::new() } else { format!(" run={}", self.who.run) };
        let seconds = (now - self.since).max(0.0);
        let w = &self.who;
        format!("{} project={} state={state} seconds={seconds:.0} context={}{run} by={}", w.pid, w.project, self.context(all), w.submitter)
    }
}

struct Inner {
    running: Vec<Query>,
    /// In the order of their arrival.
    waiting: Vec<Query>,
    /// When each group got its last turn, as a count.
    served: HashMap<String, u64>,
    count: u64,
    /// Whether the last turn went to a person while an agent waited.
    person_before_agent: bool,
    bytes_per_token: f64,
    /// Why there is no gate, although the settings ask for one.
    problem: Option<String>,
}

impl Inner {
    /// Who is next: the group with the fewest running queries, then people, then the group that has waited the longest for
    /// its turn. So a review with a hundred questions does not hold up a single one. After a person who went before an agent
    /// it is the turn of the agents, or a person with many questions would hold them up for ever.
    fn next(&self) -> Option<&Query> {
        let score = |q: &Query| {
            let group = q.who.group();
            let has = self.running.iter().filter(|r| r.who.group() == group).count();
            (has, (q.who.submitter == "human") == self.person_before_agent, self.served.get(&group).copied().unwrap_or(0), q.id)
        };
        self.waiting.iter().min_by_key(|q| score(q))
    }

    fn context(&self, all: u64) -> u64 {
        self.running.iter().map(|q| q.context(all)).sum()
    }
}

pub struct Gate {
    /// How many queries at once, and how many tokens they may have together. No limit if 0.
    queries: usize,
    context: u64,
    /// Host and port of the model, if there is one.
    server: String,
    /// See `ASK`.
    ask: Duration,
    /// Whether the model was seen to answer other requests during a query. Some servers do one thing at a time: then
    /// their silence means nothing.
    talks: AtomicBool,
    inner: Mutex<Inner>,
    changed: Condvar,
}

/// The room of one query. It is free again when this is dropped.
struct Turn<'a> {
    gate: &'a Gate,
    id: u64,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.gate.lock().running.retain(|q| q.id != self.id);
        self.gate.changed.notify_all();
    }
}

impl Gate {
    pub fn new(config: &Config) -> Arc<Self> {
        let inner = Inner { running: Vec::new(), waiting: Vec::new(), served: HashMap::new(), count: 0, person_before_agent: false, bytes_per_token: BYTES_PER_TOKEN, problem: None };
        Arc::new(Gate {
            queries: config.ai_queries as usize,
            context: config.ai_context,
            server: config.ai_server.clone(),
            ask: ASK,
            talks: AtomicBool::new(false),
            inner: Mutex::new(inner),
            changed: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A panic of another thread leaves the lists usable.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wait for a turn. `alive` is called about once a second, and says whether anybody still waits for the answer.
    fn enter(&self, who: Who, bytes: usize, longest: Option<u64>, alive: &mut dyn FnMut() -> bool) -> Option<Turn<'_>> {
        let mut inner = self.lock();
        inner.count += 1;
        let id = inner.count;
        let prompt = (bytes as f64 / inner.bytes_per_token) as u64;
        inner.waiting.push(Query { id, who, since: computer::now(), prompt, longest, answer: 0 });
        let mut looked = Instant::now();
        loop {
            // The next one waits until it fits. Smaller ones do not overtake it, or it might wait for ever.
            let free = self.queries == 0 || inner.running.len() < self.queries;
            let fits = |q: &Query| self.context == 0 || inner.running.is_empty() || inner.context(self.context) + q.context(self.context) <= self.context;
            if free && inner.next().is_some_and(|q| q.id == id && fits(q)) {
                break;
            }
            inner = self.changed.wait_timeout(inner, Duration::from_secs(1)).unwrap_or_else(|e| e.into_inner()).0;
            if looked.elapsed() >= Duration::from_secs(1) {
                looked = Instant::now();
                // It may write to a slow client, so without the lock.
                drop(inner);
                let still = alive();
                inner = self.lock();
                if !still {
                    inner.waiting.retain(|q| q.id != id);
                    self.changed.notify_all();
                    return None;
                }
            }
        }
        let at = inner.waiting.iter().position(|q| q.id == id)?;
        let mut q = inner.waiting.remove(at);
        inner.person_before_agent = q.who.submitter == "human" && inner.waiting.iter().any(|w| w.who.submitter != "human");
        q.since = computer::now();
        inner.count += 1;
        if inner.served.len() >= GROUPS {
            inner.served.clear();
        }
        let count = inner.count;
        inner.served.insert(q.who.group(), count);
        inner.running.push(q);
        // There may be room for another one.
        self.changed.notify_all();
        Some(Turn { gate: self, id })
    }

    /// The answer has grown by so many tokens.
    fn grow(&self, id: u64, tokens: u64) {
        if let Some(q) = self.lock().running.iter_mut().find(|q| q.id == id) {
            q.answer += tokens;
        }
    }

    /// An answer told how many tokens its query had.
    fn learn(&self, bytes: usize, tokens: u64) {
        // Of a short query the template of the model is the larger part.
        if tokens >= 200 {
            let mut inner = self.lock();
            let seen = (bytes as f64 / tokens as f64).clamp(1.0, 8.0);
            inner.bytes_per_token += LEARN * (seen - inner.bytes_per_token);
        }
    }

    /// Queries that run, and that wait.
    pub fn counts(&self) -> (usize, usize) {
        let inner = self.lock();
        (inner.running.len(), inner.waiting.len())
    }

    /// Lines for `batchli status`.
    pub fn describe(&self, now: f64) -> Vec<(String, String)> {
        if self.server.is_empty() {
            return Vec::new();
        }
        let inner = self.lock();
        if let Some(problem) = &inner.problem {
            return vec![("ai_problem".into(), problem.clone())];
        }
        let limits = format!("queries={} context_limit={}", self.queries, self.context);
        let count = format!("running={} waiting={} context={} {limits}", inner.running.len(), inner.waiting.len(), inner.context(self.context));
        let running = inner.running.iter().map(|q| q.line("running", self.context, now));
        let waiting = inner.waiting.iter().map(|q| q.line("waiting", self.context, now));
        std::iter::once(("ai".to_string(), count)).chain(running.chain(waiting).map(|l| ("query".to_string(), l))).collect()
    }

    /// Open the gate, if the settings name a model.
    pub fn open(self: &Arc<Self>, listen: &str) {
        if self.server.is_empty() {
            return;
        }
        match TcpListener::bind(listen) {
            Ok(listener) => {
                let gate = self.clone();
                std::thread::spawn(move || gate.listen(&listener));
            }
            // The queue of jobs works without it.
            Err(e) => {
                let problem = format!("no gate for the AI model at {listen}: {e}. When it is free: systemctl --user restart batchlid");
                tell(Level::Error, &problem);
                self.lock().problem = Some(problem);
            }
        }
    }

    fn listen(self: &Arc<Self>, listener: &TcpListener) {
        for client in listener.incoming() {
            match client {
                Ok(client) => {
                    let gate = self.clone();
                    // If no thread can be created the client sees a closed connection.
                    let _ = std::thread::Builder::new().spawn(move || gate.serve(client));
                }
                // Such as too many open files: not a reason to use a whole processor.
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        }
    }

    fn serve(&self, client: TcpStream) {
        let mut client = Client { stream: client, begun: false, told: Instant::now(), silence: SILENCE };
        if let Err((status, problem)) = self.pass(&mut client) {
            client.fail(status, &problem);
        }
    }

    /// One request and its answer. The connection ends with it.
    fn pass(&self, client: &mut Client) -> Result<(), (u16, String)> {
        let limit = Some(Duration::from_secs(30));
        let _ = client.stream.set_read_timeout(limit);
        let _ = client.stream.set_write_timeout(limit);
        let _ = client.stream.set_nodelay(true);
        let bad = |e: String| (400, e);
        let (head, mut rest) = read_head(&mut client.stream, &mut || false).map_err(bad)?;
        let head = Head::read(&head).map_err(bad)?;
        if head.get("expect").is_some() {
            let _ = client.stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
        }
        let body = head.body(&mut rest, &mut client.stream).map_err(bad)?;
        let path = head.first.split(' ').nth(1).unwrap_or("").split('?').next().unwrap_or("");
        let works = head.first.starts_with("POST ") && WORK.contains(&path.trim_end_matches('/').rsplit('/').next().unwrap_or(""));
        let (streams, longest) = if works { wishes(&body) } else { (false, None) };
        let turn = if works {
            let who = who(&client.stream);
            let turn = self.enter(who, body.len(), longest, &mut || client.waits(streams));
            // Nobody is there to be told.
            let Some(turn) = turn else { return Ok(()) };
            if !self.reacts(&mut || client.waits(streams)) {
                return if gone(&client.stream) { Ok(()) } else { Err(self.gave_up(format!("it takes connections, but did not react {MISSED} times"))) };
            }
            Some(turn)
        } else {
            None
        };
        self.forward(client, &head, &body, streams, turn.as_ref().map(|t| t.id))
    }

    /// Before a query, as long as it is not known whether the model answers anything during one: a model that has nothing to
    /// do must answer. Otherwise one that hangs already could keep the first query for `LONGEST_SILENCE`.
    fn reacts(&self, alive: &mut dyn FnMut() -> bool) -> bool {
        if self.talks.load(Ordering::Relaxed) || self.counts().0 > 1 {
            return true;
        }
        // Without a connection the query itself will tell the reason.
        (0..MISSED).any(|_| alive() && health(&self.server, self.ask) != Ok(false))
    }

    fn gave_up(&self, why: String) -> (u16, String) {
        let problem = format!("the AI model at {} does not answer: {why}", self.server);
        tell(Level::Warning, &problem);
        (502, problem)
    }

    fn forward(&self, client: &mut Client, head: &Head, body: &[u8], streams: bool, id: Option<u64>) -> Result<(), (u16, String)> {
        let far = |e: String| (502, format!("the AI model at {} does not answer: {e}", self.server));
        let mut server = connect(&self.server).map_err(far)?;
        keep_alive(&server);
        let _ = server.set_nodelay(true);
        let _ = server.set_write_timeout(Some(Duration::from_secs(60)));
        // So often it is noticed that the client has gone. The model then stops too, since this closes the connection.
        let _ = server.set_read_timeout(Some(Duration::from_secs(1)));
        server.write_all(&head.for_server(&self.server, body.len())).and_then(|()| server.write_all(body)).map_err(|e| far(e.to_string()))?;

        // The model says nothing while it reads a long query.
        let mut pulse = Pulse::new(self);
        let mut lost = None;
        let begin = read_head(&mut server, &mut || {
            lost = pulse.lost();
            lost.is_some() || !client.waits(streams)
        });
        let (text, rest) = match begin {
            Ok(x) => x,
            Err(_) if gone(&client.stream) => return Ok(()),
            Err(e) => return Err(self.gave_up(lost.unwrap_or(e))),
        };
        pulse.heard();
        let answer = Head::read(&text).map_err(far)?;
        let good = answer.first.split(' ').nth(1) == Some("200");
        if streams && good && !client.begun && !client.wait_more() {
            return Ok(());
        }
        // When the client got its first lines already, only the content can follow.
        let mut chunks = (client.begun && answer.chunked()).then(Chunks::default);
        let length = answer.get("content-length").and_then(|v| v.parse::<usize>().ok());
        if !client.begun && client.stream.write_all(&answer.for_client()).is_err() {
            return Ok(());
        }
        let (mut tail, mut error, mut seen) = (Vec::new(), Vec::new(), 0);
        let mut piece = rest;
        let mut buffer = vec![0; 1 << 16];
        loop {
            seen += piece.len();
            let content = match &mut chunks {
                Some(c) => c.feed(&piece).map_err(far)?,
                None => std::mem::take(&mut piece),
            };
            if client.begun && !good {
                error.extend_from_slice(&content);
            } else if client.stream.write_all(&content).is_err() {
                return Ok(());
            }
            client.told = Instant::now();
            if let Some(id) = id {
                // One event of a stream is about one token.
                let events = content.windows(6).filter(|w| w == b"data: ").count() as u64;
                if events > 0 {
                    self.grow(id, events);
                }
                tail.extend_from_slice(&content);
                let old = tail.len().saturating_sub(TAIL);
                tail.drain(..old);
            }
            if chunks.as_ref().is_some_and(|c| c.done) || length.is_some_and(|l| seen >= l) {
                break;
            }
            let n = loop {
                match server.read(&mut buffer) {
                    Ok(n) => break n,
                    Err(e) if quiet(&e) => {
                        if let Some(why) = pulse.lost() {
                            let problem = self.gave_up(why);
                            // In the middle of an answer that is not a stream, only the end of the connection can tell it.
                            return if client.begun { Err(problem) } else { Ok(()) };
                        }
                        // A comment may only stand between two events.
                        let between = streams && client.begun && good && (tail.is_empty() || tail.ends_with(b"\n\n"));
                        if !client.waits(between) {
                            return Ok(());
                        }
                    }
                    // The client notices that the answer is not complete.
                    Err(_) => break 0,
                }
            };
            if n == 0 {
                break;
            }
            pulse.heard();
            piece = buffer[..n].to_vec();
        }
        if client.begun && !good {
            return Err((502, String::from_utf8_lossy(&error).into_owned()));
        }
        if let Some(tokens) = number_after(&tail, "\"prompt_tokens\":") {
            self.learn(body.len(), tokens);
        }
        Ok(())
    }
}

fn connect(server: &str) -> Result<TcpStream, String> {
    let mut error = "no address".to_string();
    for address in server.to_socket_addrs().map_err(|e| e.to_string())? {
        match TcpStream::connect_timeout(&address, Duration::from_secs(10)) {
            Ok(s) => return Ok(s),
            Err(e) => error = e.to_string(),
        }
    }
    Err(error)
}

/// Whether the model answers a small request, no matter what. An error if there is not even a connection.
fn health(server: &str, limit: Duration) -> Result<bool, String> {
    let mut stream = connect(server)?;
    let limit = Some(limit.min(Duration::from_secs(10)));
    let _ = stream.set_read_timeout(limit);
    let _ = stream.set_write_timeout(limit);
    let ask = format!("GET /health HTTP/1.1\r\nHost: {server}\r\nConnection: close\r\n\r\n");
    let mut buffer = [0; 1 << 12];
    let answered = stream.write_all(ask.as_bytes()).is_ok() && matches!(stream.read(&mut buffer), Ok(n) if n > 0);
    // Take the rest too, or the model would see a broken connection.
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let rest = (0..16).take_while(|_| answered && matches!(stream.read(&mut buffer), Ok(n) if n > 0));
    rest.for_each(drop);
    Ok(answered)
}

/// Finds out whether a silent model still works on a query. Otherwise a computer that was switched off would keep the turn
/// for ever, because the client gets signs of life and does not give up either.
struct Pulse<'a> {
    gate: &'a Gate,
    heard: Instant,
    asked: Instant,
    missed: u32,
    /// The answer to a first question, as long as it is not known whether the model answers any during a query.
    first: Option<Receiver<bool>>,
}

impl<'a> Pulse<'a> {
    fn new(gate: &'a Gate) -> Self {
        let first = (!gate.talks.load(Ordering::Relaxed)).then(|| {
            let (tell, first) = channel();
            let (server, limit) = (gate.server.clone(), gate.ask);
            // Beside the query, which must not wait for this.
            let _ = std::thread::Builder::new().spawn(move || tell.send(health(&server, limit) == Ok(true)));
            first
        });
        Pulse { gate, heard: Instant::now(), asked: Instant::now(), missed: 0, first }
    }

    fn heard(&mut self) {
        (self.heard, self.asked, self.missed) = (Instant::now(), Instant::now(), 0);
    }

    /// Called about once a second while nothing comes. Tells why there is no hope any more.
    fn lost(&mut self) -> Option<String> {
        if self.heard.elapsed() >= LONGEST_SILENCE {
            return Some(format!("nothing came for {} s", LONGEST_SILENCE.as_secs()));
        }
        // The query has not ended, so the model answered during it.
        if self.first.as_ref().is_some_and(|f| f.try_recv() == Ok(true)) {
            self.gate.talks.store(true, Ordering::Relaxed);
        }
        if self.asked.elapsed() < self.gate.ask {
            return None;
        }
        match health(&self.gate.server, self.gate.ask) {
            Ok(true) => {
                self.gate.talks.store(true, Ordering::Relaxed);
                self.missed = 0;
            }
            Ok(false) if !self.gate.talks.load(Ordering::Relaxed) => self.missed = 0,
            Ok(false) | Err(_) => self.missed += 1,
        }
        self.asked = Instant::now();
        (self.missed >= MISSED).then(|| format!("it stopped in the middle of a query, and did not react {MISSED} times"))
    }
}

struct Client {
    stream: TcpStream,
    /// Whether the first lines of an answer were sent, to keep the client waiting.
    begun: bool,
    /// When it last heard something, and after how long it hears something again.
    told: Instant,
    silence: Duration,
}

impl Client {
    /// Whether it still waits. If it reads a stream it gets a sign of life now and then.
    fn waits(&mut self, streams: bool) -> bool {
        !gone(&self.stream) && (!streams || self.told.elapsed() < self.silence || self.wait_more())
    }

    /// Send a sign of life: a comment, which readers of an event stream skip.
    fn wait_more(&mut self) -> bool {
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
        let text = format!("{}: please wait\n\n", if self.begun { "" } else { head });
        self.begun = true;
        self.told = Instant::now();
        self.stream.write_all(text.as_bytes()).is_ok()
    }

    /// Tell a problem in the form that clients of such models know. `problem` may have that form already.
    fn fail(&mut self, status: u16, problem: &str) {
        let known = problem.trim_start().starts_with('{');
        let text = if known { problem.replace(['\r', '\n'], " ") } else { format!("{{\"error\":{{\"code\":{status},\"message\":\"batchli: {}\"}}}}", escape(problem)) };
        let all = if self.begun {
            format!("data: {text}\n\n")
        } else {
            let name = if status == 400 { "Bad Request" } else { "Bad Gateway" };
            format!("HTTP/1.1 {status} {name}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len())
        };
        let _ = self.stream.write_all(all.as_bytes());
    }
}

fn escape(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>().replace('\\', "\\\\").replace('"', "\\\"")
}

/// Whether a query asks for a stream, and the longest answer that it allows. Only its own fields count, not those in the
/// texts and tools that it contains. If several limits are given, the largest one counts.
fn wishes(body: &[u8]) -> (bool, Option<u64>) {
    let fields = json::fields(body);
    let streams = fields.iter().any(|(k, v)| *k == b"stream" && *v == b"true");
    let limits = fields.iter().filter(|(k, _)| LONGEST.iter().any(|l| l.as_bytes() == *k));
    (streams, limits.filter_map(|(_, v)| std::str::from_utf8(v).ok()?.parse().ok()).max())
}

/// The last whole number that follows this key.
fn number_after(text: &[u8], key: &str) -> Option<u64> {
    let text = String::from_utf8_lossy(text);
    let digits: String = text.rsplit_once(key)?.1.trim_start().chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// Let the kernel ask now and then whether the other end still knows this connection. After a restart it does not.
fn keep_alive(stream: &TcpStream) {
    let settings =
        [(libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1), (libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 30), (libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 10), (libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 6)];
    for (level, name, value) in settings {
        // SAFETY: the value is one valid integer of the given size, and the descriptor is open while `stream` lives.
        unsafe { libc::setsockopt(stream.as_raw_fd(), level, name, (&raw const value).cast(), size_of::<libc::c_int>() as libc::socklen_t) };
    }
}

fn quiet(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted)
}

/// Whether the other end has closed the connection. A client that closes only its writing half looks the same, and loses its
/// query too: to go on for all who left would keep the model busy with answers that nobody reads.
fn gone(stream: &TcpStream) -> bool {
    let mut byte = 0u8;
    // SAFETY: the buffer is one valid byte, and the descriptor is open while `stream` lives.
    unsafe { libc::recv(stream.as_raw_fd(), (&raw mut byte).cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) == 0 }
}

/// Read up to the empty line. Also returns what came after it. While nothing comes, `stop` may end it.
fn read_head(stream: &mut TcpStream, stop: &mut dyn FnMut() -> bool) -> Result<(Vec<u8>, Vec<u8>), String> {
    let (mut all, mut buffer) = (Vec::new(), [0; 1 << 14]);
    let start = Instant::now();
    loop {
        if let Some(end) = all.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = all.split_off(end + 4);
            return Ok((all, rest));
        }
        if all.len() > MAX_HEAD {
            return Err("the first lines are too long".into());
        }
        match stream.read(&mut buffer) {
            Ok(0) => return Err("the connection was closed".into()),
            Ok(n) => all.extend_from_slice(&buffer[..n]),
            // A model may think for long before its first word, a client that asks may not.
            Err(e) if quiet(&e) && !stop() && start.elapsed() < Duration::from_secs(3600) && stream.read_timeout().ok().flatten() == Some(Duration::from_secs(1)) => {}
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// The first lines of a request or an answer.
struct Head {
    first: String,
    fields: Vec<(String, String)>,
}

impl Head {
    fn read(bytes: &[u8]) -> Result<Self, String> {
        let text = std::str::from_utf8(bytes).map_err(|_| "the first lines are not text")?;
        let mut lines = text.trim_end().split("\r\n");
        let first = lines.next().unwrap_or("").to_string();
        if !first.contains("HTTP/1.") {
            return Err("this is not HTTP/1.1".into());
        }
        let field = |l: &str| l.split_once(':').map(|(k, v)| (k.to_string(), v.trim().to_string()));
        let fields = lines.map(field).collect::<Option<_>>().ok_or("a line has no colon")?;
        Ok(Head { first, fields })
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.fields.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    fn chunked(&self) -> bool {
        self.get("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    }

    fn body(&self, rest: &mut Vec<u8>, stream: &mut TcpStream) -> Result<Vec<u8>, String> {
        let mut buffer = vec![0; 1 << 16];
        let mut more = |all: &mut Vec<u8>| match stream.read(&mut buffer) {
            Ok(0) => Err("the request is not complete".to_string()),
            Ok(n) => {
                all.extend_from_slice(&buffer[..n]);
                Ok(())
            }
            Err(e) => Err(e.to_string()),
        };
        let mut all = Vec::new();
        if self.chunked() {
            let mut chunks = Chunks::default();
            loop {
                all.extend(chunks.feed(rest)?);
                rest.clear();
                if chunks.done {
                    return Ok(all);
                }
                if all.len() > MAX_BODY {
                    return Err("the request is too long".into());
                }
                more(rest)?;
            }
        }
        let length = self.get("content-length").map_or(Ok(0), |v| v.parse::<usize>().map_err(|_| "a bad Content-Length"))?;
        if length > MAX_BODY {
            return Err("the request is too long".into());
        }
        all.append(rest);
        while all.len() < length {
            more(&mut all)?;
        }
        all.truncate(length);
        Ok(all)
    }

    fn write(&self, without: &[&str], with: &str) -> Vec<u8> {
        let mut text = format!("{}\r\n", self.first);
        for (k, v) in self.fields.iter().filter(|(k, _)| !without.iter().any(|w| k.eq_ignore_ascii_case(w))) {
            text += &format!("{k}: {v}\r\n");
        }
        (text + with + "\r\n").into_bytes()
    }

    /// Without compression, so that the tokens can be counted.
    fn for_server(&self, server: &str, length: usize) -> Vec<u8> {
        let own = ["host", "connection", "keep-alive", "content-length", "transfer-encoding", "expect", "accept-encoding"];
        self.write(&own, &format!("Host: {server}\r\nContent-Length: {length}\r\nConnection: close\r\n"))
    }

    fn for_client(&self) -> Vec<u8> {
        self.write(&["connection", "keep-alive"], "Connection: close\r\n")
    }
}

/// Takes the content out of a chunked transfer.
#[derive(Default)]
struct Chunks {
    line: Vec<u8>,
    left: usize,
    /// The line end after the content of a chunk.
    ending: bool,
    last: bool,
    done: bool,
}

impl Chunks {
    fn feed(&mut self, mut bytes: &[u8]) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        while !bytes.is_empty() && !self.done {
            if self.left > 0 {
                let n = self.left.min(bytes.len());
                out.extend_from_slice(&bytes[..n]);
                bytes = &bytes[n..];
                self.left -= n;
                self.ending = self.left == 0;
                continue;
            }
            let (byte, rest) = (bytes[0], &bytes[1..]);
            bytes = rest;
            if byte != b'\n' {
                self.line.push(byte);
                if self.line.len() > MAX_HEAD {
                    return Err("a bad chunk".into());
                }
                continue;
            }
            let line = std::mem::take(&mut self.line);
            let line = String::from_utf8_lossy(&line);
            let line = line.trim();
            if std::mem::take(&mut self.ending) {
                continue;
            }
            if self.last {
                // Lines may follow the last chunk, up to an empty one.
                self.done = line.is_empty();
                continue;
            }
            self.left = usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16).map_err(|_| "a bad chunk")?;
            self.last = self.left == 0;
        }
        Ok(out)
    }
}

/// Find out who asks, from the process at the other end. Then agent programs need not tell it.
fn who(stream: &TcpStream) -> Who {
    let unknown = || Who { project: "/".into(), submitter: "agent:unknown".into(), ..Who::default() };
    let (Ok(peer), Ok(own)) = (stream.peer_addr(), stream.local_addr()) else { return unknown() };
    let Some(pid) = ["/proc/net/tcp", "/proc/net/tcp6"].iter().find_map(|table| {
        let text = std::fs::read_to_string(table).ok()?;
        owner(inode(&text, peer, own)?)
    }) else {
        return unknown();
    };
    let terminal = [0, 2].iter().any(|fd| {
        std::fs::read_link(format!("/proc/{pid}/fd/{fd}")).is_ok_and(|p| p.starts_with("/dev/pts") || p.starts_with("/dev/tty"))
    });
    // Some programs start others without their variables, so those of the parents count too.
    let mut above = pid;
    let mut variables = HashMap::new();
    for _ in 0..30 {
        let text = std::fs::read(format!("/proc/{above}/environ")).unwrap_or_default();
        for line in text.split(|b| *b == 0) {
            if let Some((k, v)) = String::from_utf8_lossy(line).split_once('=') {
                variables.entry(k.to_string()).or_insert(v.to_string());
            }
        }
        let known = ["BATCHLI_SUBMITTER", "CLAUDE_CODE_SESSION_ID"].iter().any(|k| variables.contains_key(*k));
        match parent(above) {
            Some(p) if p > 1 && !known => above = p,
            _ => break,
        }
    }
    let get = |key: &str| variables.get(key).cloned();
    let folder = std::fs::read_link(format!("/proc/{pid}/cwd")).unwrap_or_else(|_| "/".into());
    // A job may work in any folder. It asks for the project and the run that it belongs to.
    let run = get("BATCHLI_JOB").map(|job| job.split('/').next().unwrap_or("").to_string());
    let project = run.as_ref().and_then(|_| get("BATCHLI_PROJECT")).unwrap_or_else(|| project_of(Path::new(&folder)).display().to_string());
    // The lines of `batchli status` are separated by spaces.
    let word = |s: String| s.replace(|c: char| c.is_whitespace() || c.is_control(), "_");
    Who { pid, project: word(project), submitter: submitter(&get, terminal), run: word(run.unwrap_or_default()) }
}

/// An address in /proc/net/tcp or tcp6: words of 32 bits in the byte order of this computer, then the port. An IPv4 address
/// may be written as one of IPv6.
fn address(text: &str) -> Option<(IpAddr, u16)> {
    let (ip, port) = text.rsplit_once(':')?;
    let word = |i: usize| Some(u32::from_str_radix(ip.get(8 * i..8 * i + 8)?, 16).ok()?.to_ne_bytes());
    let ip = match ip.len() {
        8 => IpAddr::from(word(0)?),
        32 => {
            let mut bytes = [0; 16];
            for (i, part) in bytes.chunks_exact_mut(4).enumerate() {
                part.copy_from_slice(&word(i)?);
            }
            IpAddr::from(bytes)
        }
        _ => return None,
    };
    Some((ip.to_canonical(), u16::from_str_radix(port, 16).ok()?))
}

/// The number of the socket between these addresses, in a table such as /proc/net/tcp. The ports alone do not name it: the
/// connection from the gate to the model may have the same ones.
fn inode(table: &str, from: SocketAddr, to: SocketAddr) -> Option<u64> {
    let is = |text: &str, a: SocketAddr| address(text) == Some((a.ip().to_canonical(), a.port()));
    table.lines().skip(1).find_map(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        (is(f.get(1)?, from) && is(f.get(2)?, to)).then(|| f.get(9)?.parse().ok()).flatten()
    })
}

/// The process that has this socket.
fn owner(inode: u64) -> Option<i32> {
    let name = format!("socket:[{inode}]");
    let pids = std::fs::read_dir("/proc").ok()?.flatten().filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok());
    let has = |pid: &i32| {
        let files = std::fs::read_dir(format!("/proc/{pid}/fd")).into_iter().flatten().flatten();
        files.into_iter().any(|f| std::fs::read_link(f.path()).is_ok_and(|l| l.as_os_str() == name.as_str()))
    };
    // The newest processes first: an agent program has often just started.
    let mut pids: Vec<i32> = pids.collect();
    pids.sort_unstable_by(|a, b| b.cmp(a));
    pids.into_iter().find(|p| has(p))
}

fn parent(pid: i32) -> Option<i32> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name before the last bracket may contain anything.
    text.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::Sender;

    fn gate(queries: u32, context: u64, server: &str) -> Arc<Gate> {
        let mut c = Config::for_computer(100 << 30, 32, 0);
        (c.ai_queries, c.ai_context, c.ai_server) = (queries, context, server.to_string());
        let g = Gate::new(&c);
        // Then it asks nothing before a query.
        g.talks.store(true, Ordering::Relaxed);
        g
    }
    fn until(what: impl Fn() -> bool) {
        let start = Instant::now();
        while !what() {
            assert!(start.elapsed() < Duration::from_secs(10), "it did not happen");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    /// Ask in a thread. It tells its name when it has its turn, and ends when the returned sender is dropped.
    fn ask(gate: &Arc<Gate>, by: &str, run: &str, tokens: u64, name: usize, told: &Sender<usize>) -> Sender<()> {
        let (end, wait) = channel::<()>();
        let (g, told) = (gate.clone(), told.clone());
        let who = Who { pid: 1, project: "/p".into(), submitter: by.into(), run: run.into() };
        let before = gate.counts();
        std::thread::spawn(move || {
            let _turn = g.enter(who, (tokens as f64 * BYTES_PER_TOKEN) as usize, Some(4096), &mut || true).unwrap();
            told.send(name).unwrap();
            let _ = wait.recv();
        });
        until(|| gate.counts().0 + gate.counts().1 > before.0 + before.1);
        end
    }
    fn next(got: &Receiver<usize>) -> usize {
        got.recv_timeout(Duration::from_secs(10)).unwrap()
    }

    #[test]
    fn a_long_review_does_not_hold_up_others() {
        let g = gate(1, 0, "x:1");
        let (told, got) = channel();
        let all = [("agent:1", "review"), ("agent:1", "review"), ("agent:1", "review"), ("agent:2", ""), ("human", "")];
        let mut ends: Vec<Option<Sender<()>>> = all.iter().enumerate().map(|(i, (by, run))| Some(ask(&g, by, run, 1, i, &told))).collect();
        assert_eq!(g.counts(), (1, 4));
        let mut order = Vec::new();
        for _ in 0..5 {
            let i = next(&got);
            order.push(i);
            assert_eq!(g.counts().0, 1);
            ends[i] = None;
        }
        assert_eq!(order, [0, 4, 3, 1, 2]);
        until(|| g.counts() == (0, 0));
    }

    #[test]
    fn a_person_with_many_questions_does_not_hold_up_an_agent() {
        let g = gate(1, 0, "x:1");
        let (told, got) = channel();
        let mut end = Some(ask(&g, "human", "", 1, 0, &told));
        assert_eq!(next(&got), 0);
        let _agents = [ask(&g, "agent:1", "", 1, 100, &told), ask(&g, "agent:1", "", 1, 101, &told)];
        let mut order = Vec::new();
        // The person always has the next question ready.
        for i in 1..4 {
            let waiting = ask(&g, "human", "", 1, i, &told);
            drop(end.take());
            order.push(next(&got));
            end = Some(waiting);
            if order.last() >= Some(&100) {
                break;
            }
        }
        assert_eq!(order, [1, 100], "people first, but not twice");
    }

    #[test]
    fn only_the_fields_of_the_query_itself_count() {
        let tool = r#"{"max_tokens":4096,"stream" : false,"tools":[{"example":{"max_tokens":16,"stream":true}}],"x":"\"stream\":true"}"#;
        assert_eq!(wishes(tool.as_bytes()), (false, Some(4096)));
        assert_eq!(wishes(br#"{"tools":[{"max_tokens":16}]}"#), (false, None), "no limit of its own");
        assert_eq!(wishes(b"{\"stream\"\n:\ttrue, \"n_predict\": -1}"), (true, None));
        assert_eq!(wishes(br#"{"max_tokens":5,"max_completion_tokens":7}"#), (false, Some(7)));
        assert_eq!(wishes(b""), (false, None));
    }

    #[test]
    fn a_query_without_a_limit_of_its_own_has_the_context_alone() {
        // Through HTTP, with one query already there that takes a little.
        for (body, runs) in [(r#"{"max_tokens":50}"#, 2), (r#"{"tools":[{"max_tokens":50}]}"#, 1)] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let g = gate(2, 1000, &listener.local_addr().unwrap().to_string());
            let first = g.enter(Who::default(), 3, Some(50), &mut || true).unwrap();
            let request = format!("POST /v1/messages HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}", body.len());
            let g2 = g.clone();
            let asks = std::thread::spawn(move || through(&g2, false, &request));
            until(|| g.counts().0 + g.counts().1 == 2);
            std::thread::sleep(Duration::from_millis(100));
            assert_eq!(g.counts().0, runs, "{body}");
            drop(first);
            let mut model = listener.accept().unwrap().0;
            read_head(&mut model, &mut || false).unwrap();
            model.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").unwrap();
            assert!(asks.join().unwrap().ends_with("ok"));
        }
    }

    #[test]
    fn who_waits_for_a_stream_hears_something() {
        for (body, hears) in [(r#"{"stream" : true}"#, true), (r#"{"stream" : false}"#, false)] {
            let g = gate(1, 0, &model("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").0);
            let first = g.enter(Who::default(), 1, None, &mut || true).unwrap();
            let request = format!("POST /v1/messages HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}", body.len());
            let g2 = g.clone();
            // The time without a sign of life is 0 here, so one comes in each round.
            let asks = std::thread::spawn(move || through(&g2, false, &request));
            until(|| g.counts().1 == 1);
            std::thread::sleep(Duration::from_millis(1500));
            drop(first);
            let got = asks.join().unwrap();
            assert_eq!(got.contains(": please wait\n\n"), hears, "{got}");
            assert_eq!(got.contains("text/event-stream"), hears, "{got}");
            assert!(got.ends_with("ok"), "{got}");
        }
    }

    #[test]
    fn the_context_of_all_together_is_limited() {
        let g = gate(8, 30_000, "x:1");
        let (told, got) = channel();
        // Alone, even one that is too large may try.
        let large = ask(&g, "agent:1", "", 50_000, 0, &told);
        assert_eq!(next(&got), 0);
        let a = ask(&g, "agent:1", "", 10_000, 1, &told);
        assert!(got.recv_timeout(Duration::from_millis(100)).is_err());
        drop(large);
        assert_eq!(next(&got), 1);
        // 14096 and 14096 fit, another 5096 do not.
        let b = ask(&g, "agent:2", "", 10_000, 2, &told);
        assert_eq!(next(&got), 2);
        let _c = ask(&g, "agent:3", "", 1000, 3, &told);
        assert_eq!(g.counts(), (2, 1));
        drop((a, b));
        assert_eq!(next(&got), 3);
    }

    #[test]
    fn a_query_reserves_the_longest_answer_that_it_allows() {
        let q = |longest, answer| Query { id: 1, who: Who::default(), since: 0.0, prompt: 1000, longest, answer };
        assert_eq!(q(Some(500), 0).context(9000), 1500);
        assert_eq!(q(Some(500), 700).context(9000), 1700);
        assert_eq!(q(Some(99_999), 0).context(9000), 9000);
        assert_eq!(q(None, 0).context(9000), 9000);
        assert_eq!((q(None, 7).context(0), q(Some(500), 7).context(0)), (1007, 1007));
    }

    #[test]
    fn who_goes_away_loses_the_turn() {
        let g = gate(1, 0, "x:1");
        let first = g.enter(Who::default(), 1, None, &mut || true).unwrap();
        assert!(g.enter(Who::default(), 1, None, &mut || false).is_none());
        assert_eq!(g.counts(), (1, 0));
        drop(first);
        assert_eq!(g.counts(), (0, 0));
    }

    #[test]
    fn chunks_in_any_pieces() {
        let text = b"4\r\nab\r\n\r\n5;x=y\r\ncdefg\r\n0\r\nMore: 1\r\n\r\n";
        for size in 1..text.len() {
            let mut c = Chunks::default();
            let out: Vec<u8> = text.chunks(size).flat_map(|p| c.feed(p).unwrap()).collect();
            assert_eq!((out.as_slice(), c.done), (b"ab\r\ncdefg".as_slice(), true), "{size}");
        }
        assert!(Chunks::default().feed(b"zz\r\n").is_err());
    }

    /// A model that answers each connection with this text, and returns what it was sent.
    fn model(answer: &'static str) -> (String, Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (sender, got) = channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut s = stream.unwrap();
                s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let (head, mut rest) = read_head(&mut s, &mut || false).unwrap();
                let body = Head::read(&head).unwrap().body(&mut rest, &mut s).unwrap();
                let _ = sender.send(String::from_utf8(head).unwrap() + std::str::from_utf8(&body).unwrap());
                s.write_all(answer.as_bytes()).unwrap();
            }
        });
        (address, got)
    }
    fn through(g: &Arc<Gate>, begun: bool, request: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let mut near = Client { stream: listener.accept().unwrap().0, begun: false, told: Instant::now(), silence: Duration::ZERO };
        client.write_all(request.as_bytes()).unwrap();
        if begun {
            assert!(near.wait_more());
        }
        if let Err((status, e)) = g.pass(&mut near) {
            near.fail(status, &e);
        }
        drop(near);
        let mut text = String::new();
        client.read_to_string(&mut text).unwrap();
        text
    }
    const ASK: &str = "POST /v1/chat/completions HTTP/1.1\r\nHost: here\r\nAuthorization: Bearer k\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n";
    const TOLD: &str = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n20\r\ndata: {\"prompt_tokens\": 1000}\r\n\n\r\n0\r\n\r\n";

    #[test]
    fn a_query_passes_with_its_key() {
        let (address, got) = model(TOLD);
        let g = gate(1, 0, &address);
        let answer = through(&g, false, ASK);
        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n") && answer.ends_with("\r\n0\r\n\r\n"), "{answer}");
        let sent = got.recv().unwrap();
        assert!(sent.contains("Authorization: Bearer k\r\n") && sent.contains(&format!("Host: {address}\r\n")), "{sent}");
        assert!(sent.contains("Content-Length: 2\r\n") && sent.ends_with("\r\n\r\n{}") && !sent.contains("chunked"), "{sent}");
        assert!(g.lock().bytes_per_token < BYTES_PER_TOKEN);
        assert_eq!(g.counts(), (0, 0));
    }

    #[test]
    fn who_had_to_wait_gets_only_the_content() {
        let g = gate(1, 0, &model(TOLD).0);
        let answer = through(&g, true, ASK);
        assert_eq!(answer.matches("HTTP/1.1").count(), 1);
        assert!(answer.ends_with(": please wait\n\ndata: {\"prompt_tokens\": 1000}\r\n\n"), "{answer}");
        let refusal = "HTTP/1.1 401 No\r\nContent-Length: 24\r\n\r\n{\"error\":\n{\"code\": 401}}";
        let answer = through(&gate(1, 0, &model(refusal).0), true, ASK);
        assert!(answer.ends_with("\n\ndata: {\"error\": {\"code\": 401}}\n\n"), "{answer}");
    }

    #[test]
    fn a_long_silence_of_the_model_is_bridged() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let g = gate(1, 0, &listener.local_addr().unwrap().to_string());
        std::thread::spawn(move || {
            let mut s = listener.accept().unwrap().0;
            read_head(&mut s, &mut || false).unwrap();
            std::thread::sleep(Duration::from_millis(1500));
            s.write_all(b"HTTP/1.1 200 OK\r\n\r\ndata: 1\n\n").unwrap();
            std::thread::sleep(Duration::from_millis(1500));
            s.write_all(b"data: 2").unwrap();
            // Nothing may be put into an event.
            std::thread::sleep(Duration::from_millis(1500));
            s.write_all(b"3\n\n").unwrap();
        });
        let ask = "POST /v1/chat/completions HTTP/1.1\r\nContent-Length: 15\r\n\r\n{\"stream\":true}";
        let answer = through(&g, false, ask);
        let wait = ": please wait\n\n";
        assert!(answer.ends_with(&format!("\r\n\r\n{wait}data: 1\n\n{wait}data: 23\n\n")), "{answer}");
    }

    /// A model that takes a query, sends `begin` and is silent for ever. It answers so many questions about its health.
    fn silent(begin: &'static str, answers: usize) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            let (mut held, mut left) = (Vec::new(), answers);
            for s in listener.incoming() {
                let mut s = s.unwrap();
                let mut text = [0; 4];
                let _ = s.read_exact(&mut text);
                if &text == b"POST" {
                    s.write_all(begin.as_bytes()).unwrap();
                } else if left > 0 {
                    left -= 1;
                    let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\n\r\n");
                }
                held.push(s);
            }
        });
        address
    }
    fn impatient(server: &str) -> Arc<Gate> {
        let mut g = gate(1, 0, server);
        Arc::get_mut(&mut g).unwrap().ask = Duration::from_millis(300);
        g.talks.store(false, Ordering::Relaxed);
        g
    }
    const STREAM: &str = "POST /v1/messages HTTP/1.1\r\nContent-Length: 15\r\n\r\n{\"stream\":true}";

    #[test]
    fn a_model_that_stops_loses_the_query_and_the_next_one_gets_its_turn() {
        for begin in ["", "HTTP/1.1 200 OK\r\n\r\ndata: a\n\n"] {
            // It answers before the query, and once during it.
            let g = impatient(&silent(begin, 2));
            let got = through(&g, true, STREAM);
            assert!(got.contains("does not answer") && got.contains("data: {\"error\""), "{got}");
            assert_eq!(got.contains("data: a\n"), !begin.is_empty());
            assert_eq!(g.counts(), (0, 0));
        }
    }

    #[test]
    fn a_model_that_hangs_already_gets_no_query() {
        let g = impatient(&silent("HTTP/1.1 200 OK\r\n\r\ndata: a\n\n", 0));
        let start = Instant::now();
        let got = through(&g, true, STREAM);
        assert!(got.contains("takes connections") && !got.contains("data: a\n"), "{got}");
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(g.counts(), (0, 0));
        // While another query runs its silence means nothing.
        let g2 = gate(2, 0, "x:1");
        g2.talks.store(false, Ordering::Relaxed);
        let _b = g2.enter(Who::default(), 1, None, &mut || true);
        let _c = g2.enter(Who::default(), 1, None, &mut || true);
        assert!(g2.reacts(&mut || false));
    }

    #[test]
    fn a_model_that_only_works_quietly_is_left_alone() {
        // One answers questions meanwhile, the other never did.
        for answers in [1000, 0] {
            let g = impatient(&silent("", answers));
            let mut pulse = Pulse::new(&g);
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(3) {
                assert_eq!(pulse.lost(), None);
                std::thread::sleep(Duration::from_millis(50));
            }
            assert_eq!(g.talks.load(Ordering::Relaxed), answers > 0);
        }
    }

    #[test]
    fn problems_are_told() {
        // Nothing listens at this port.
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let answer = through(&gate(1, 0, &port.to_string()), false, ASK);
        assert!(answer.starts_with("HTTP/1.1 502") && answer.contains("does not answer"), "{answer}");
        assert!(through(&gate(1, 0, "x:1"), false, "nonsense\r\n\r\n").starts_with("HTTP/1.1 400"));
        assert_eq!(escape("a\"b\\\n"), "a\\\"b\\\\ ");
    }

    #[test]
    fn the_process_at_the_other_end_is_known() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let w = who(&listener.accept().unwrap().0);
        assert_eq!(w.pid, std::process::id() as i32);
        assert!(!w.project.is_empty() && !w.submitter.is_empty());
        assert_eq!(parent(w.pid), Some(std::os::unix::process::parent_id() as i32));
    }

    #[test]
    fn sockets_with_the_same_ports_are_told_apart() {
        let ne = |ip: [u8; 4]| format!("{:08X}", u32::from_ne_bytes(ip));
        let line = |from: String, to: String, inode: u32| format!("0: {from}:9C40 {to}:26CB 01 0:0 00:0 0 1000 0 {inode} 1\n");
        let (here, model) = (ne([127, 0, 0, 1]), ne([192, 168, 1, 20]));
        let table = "head\n".to_string() + &line(ne([192, 168, 1, 5]), model, 11) + &line(here.clone(), here.clone(), 22);
        let (from, to): (SocketAddr, SocketAddr) = ("127.0.0.1:40000".parse().unwrap(), "127.0.0.1:9931".parse().unwrap());
        assert_eq!(inode(&table, from, to), Some(22));
        assert_eq!(inode(&table, to, from), None);
        let mapped = |ip: &str| "0".repeat(16) + &ne([0, 0, 255, 255]) + ip;
        let table = "head\n".to_string() + &line(mapped(&here), mapped(&here), 33);
        assert_eq!(inode(&table, from, to), Some(33), "IPv4 in a socket of IPv6");
        assert_eq!(address(&format!("{}{}:0001", "0".repeat(24), ne([0, 0, 0, 1]))), Some(("::1".parse().unwrap(), 1)));
        assert_eq!((address("7F:1"), address("")), (None, None));
    }

    #[test]
    fn a_gate_that_could_not_open_says_so() {
        let taken = TcpListener::bind("127.0.0.1:0").unwrap();
        let listen = taken.local_addr().unwrap().to_string();
        let g = gate(3, 0, "x:1");
        g.open(&listen);
        let lines = g.describe(0.0);
        assert!(lines.len() == 1 && lines[0].0 == "ai_problem" && lines[0].1.contains(&listen), "{lines:?}");
        drop(taken);
        let g = gate(3, 0, "x:1");
        g.open(&listen);
        assert_eq!(g.describe(0.0)[0].0, "ai");
    }

    #[test]
    fn the_lines_for_status() {
        assert_eq!(gate(1, 0, "").describe(0.0), []);
        let g = gate(3, 9000, "x:1");
        let who = Who { pid: 7, project: "/p".into(), submitter: "agent:1".into(), run: "review".into() };
        let _turn = g.enter(who, 300, Some(4096), &mut || true).unwrap();
        let lines = g.describe(computer::now() + 5.0);
        assert_eq!(lines[0], ("ai".into(), "running=1 waiting=0 context=4196 queries=3 context_limit=9000".into()));
        assert_eq!(lines[1], ("query".into(), "7 project=/p state=running seconds=5 context=4196 run=review by=agent:1".into()));
    }
}
