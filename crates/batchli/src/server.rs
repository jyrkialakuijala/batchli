//! The socket, the clock and the main loop around `Service`.

use crate::alive;
use crate::computer;
use crate::files::at;
use crate::guard::Guard;
use crate::journal;
use crate::launcher::{call_within, Systemd};
use crate::log::{tell, Level};
use crate::service::{error, Answer, Room, Service, Waiter};
use crate::settings;
use crate::wake;
use batchli_core::event::Event;
use batchli_core::message::Message;
use batchli_core::schedule::Config;
use batchli_core::state::State;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The largest request: a million items of moderate length.
const MAX_REQUEST: u64 = 1 << 28;
const SLICE: &str = "batchli.slice";
/// Seconds between copies of the journal.
const COPY_PAUSE: f64 = 3600.0;

fn folder(own: &str, base: &str, default: &str) -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os(own).filter(|p| !p.is_empty()) {
        return Ok(path.into());
    }
    if let Some(path) = std::env::var_os(base).filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(path).join("batchli"));
    }
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    Ok(PathBuf::from(home).join(default).join("batchli"))
}

pub fn root() -> Result<PathBuf, String> {
    folder("BATCHLI_ROOT", "XDG_STATE_HOME", ".local/state")
}

pub fn socket() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("BATCHLI_SOCKET").filter(|p| !p.is_empty()) {
        return Ok(path.into());
    }
    // SAFETY: getuid has no preconditions.
    let base = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(|| format!("/run/user/{}", unsafe { libc::getuid() }).into(), PathBuf::from);
    Ok(base.join("batchli.sock"))
}

/// Read one request or reply: lines up to an empty line.
pub fn receive(stream: impl Read) -> Result<Message, String> {
    let mut reader = BufReader::new(stream.take(MAX_REQUEST));
    let mut text = String::new();
    loop {
        let start = text.len();
        let n = reader.read_line(&mut text).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("the message is not complete".into());
        }
        if &text[start..] == "\n" {
            return Message::decode(&text);
        }
    }
}

struct Request {
    message: Message,
    reply: Sender<Message>,
}

/// Why the main loop wakes up before its time.
enum Wake {
    Request(Request),
    JobEnded,
}

fn serve(stream: UnixStream, requests: Sender<Wake>) {
    // A client that is silent or does not read must not hold a thread for ever.
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let answer = match receive(&stream) {
        Err(e) => error("bad_request", e, "The client and the service may have different versions"),
        Ok(message) => {
            let (reply, answer) = channel();
            if requests.send(Wake::Request(Request { message, reply })).is_err() {
                return;
            }
            loop {
                match answer.recv_timeout(Duration::from_secs(5)) {
                    Ok(m) => break m,
                    Err(RecvTimeoutError::Disconnected) => return,
                    Err(RecvTimeoutError::Timeout) if gone(&stream) => return,
                    Err(RecvTimeoutError::Timeout) => {}
                }
            }
        }
    };
    let _ = (&stream).write_all(answer.encode().as_bytes());
}

/// Whether the client has closed its end.
fn gone(stream: &UnixStream) -> bool {
    let mut byte = 0u8;
    let flags = libc::MSG_PEEK | libc::MSG_DONTWAIT;
    // SAFETY: the buffer is one valid byte, and the descriptor is open while `stream` lives.
    unsafe { libc::recv(stream.as_raw_fd(), (&raw mut byte).cast(), 1, flags) == 0 }
}

/// Only one service may use a storage folder.
fn lock(root: &Path) -> Result<File, String> {
    let path = root.join("lock");
    let file = at(&path, File::create(&path))?;
    // SAFETY: the descriptor is open while `file` lives.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(format!("another batchlid already uses {}", root.display()));
    }
    Ok(file)
}

pub fn read_config() -> Result<Config, String> {
    // SAFETY: sysconf has no preconditions.
    let cpus = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }.max(1) as u32;
    let gpus = u32::from(Path::new("/dev/nvidia0").exists());
    let defaults = Config::for_computer(computer::memory("MemTotal")?, cpus, gpus);
    let path = match std::env::var_os("BATCHLI_CONFIG") {
        Some(path) => PathBuf::from(path),
        None => folder("", "XDG_CONFIG_HOME", ".config")?.join("config"),
    };
    let text = match fs::read_to_string(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        other => at(&path, other)?,
    };
    settings::read(&text, defaults).map_err(|e| format!("{}: {e}", path.display()))
}

/// Whether these events can follow each other.
fn replay(events: &[Event]) -> Result<(), String> {
    let mut state = State::default();
    events.iter().enumerate().try_for_each(|(i, e)| state.apply(e).map_err(|e| format!("the journal contradicts itself at event {}: {e}", i + 1)))
}

/// Whether the service could start with the settings and the journal as they are now. It may run meanwhile.
pub fn check() -> Result<String, String> {
    read_config()?;
    let path = root()?.join("journal");
    let events = if path.exists() { journal::read(&path)? } else { Vec::new() };
    replay(&events)?;
    Ok(format!("the settings and the journal are good ({} events)", events.len()))
}

pub fn repair() -> Result<String, String> {
    let root = root()?;
    let _lock = lock(&root).map_err(|e| format!("{e}. Stop it first: systemctl --user stop batchlid"))?;
    journal::repair(&root.join("journal"), &replay)
}

/// Print a result for a person, and return the exit code.
pub fn report(result: Result<String, String>) -> i32 {
    match result {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err(e) => {
            eprintln!("batchlid: {e}");
            1
        }
    }
}

pub fn main() -> i32 {
    match run() {
        Ok(()) => 0,
        Err(e) => {
            tell(Level::Critical, &e);
            1
        }
    }
}

fn run() -> Result<(), String> {
    let (root, socket) = (root()?, socket()?);
    at(&root, fs::create_dir_all(&root))?;
    // Logs and environments may contain private things.
    at(&root, fs::set_permissions(&root, fs::Permissions::from_mode(0o700)))?;
    let _lock = lock(&root)?;
    let mut config = read_config()?;
    let program = std::env::current_exe().map_err(|e| e.to_string())?;
    let slice = std::env::var("BATCHLI_SLICE").unwrap_or_else(|_| SLICE.into());
    let mut launcher = Systemd::new(program.clone(), &slice);
    if config.tentative {
        let path = wake::path(&root);
        match Guard::new(config.least_free_memory, move || wake::wake(&path)) {
            Ok(guard) => launcher.guard(guard),
            Err(e) => {
                tell(Level::Warning, &format!("{e}. No tentative jobs"));
                config.tentative = false;
            }
        }
    }
    launcher.cap_all(config.most_together(computer::memory("MemTotal")?))?;
    let mut service = Service::open(&root, config, launcher, &computer::boot()?, program.parent().map(Path::to_path_buf))
        .map_err(|e| if e.contains("journal") { format!("{e}. See: batchlid repair") } else { e })?;

    let version = env!("CARGO_PKG_VERSION");
    service.ai.open(&service.config.ai_listen);
    let started = service.started(version, computer::now());
    tell(Level::Info, &started.encode_line().replace('\t', " "));

    let _ = fs::remove_file(&socket);
    let listener = at(&socket, UnixListener::bind(&socket))?;
    at(&socket, fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)))?;
    let (sender, requests) = channel::<Wake>();
    match wake::open(&root) {
        Ok(socket) => {
            let sender = sender.clone();
            std::thread::spawn(move || while socket.recv(&mut [0; 8]).is_ok() && sender.send(Wake::JobEnded).is_ok() {});
        }
        // Then the ends of jobs are noticed in the next round.
        Err(e) => tell(Level::Warning, &e),
    }
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let sender = sender.clone();
            // If no thread can be created the client sees a closed connection.
            let _ = std::thread::Builder::new().spawn(move || serve(stream, sender));
        }
    });

    alive::ready();
    let mut copy_at = f64::NEG_INFINITY;
    let copy_problem = Arc::new(Mutex::new(String::new()));
    let mut waiters: Vec<(Waiter, Sender<Message>)> = Vec::new();
    let mut trouble = String::new();
    loop {
        alive::works();
        if computer::now() >= copy_at {
            copy_at = computer::now() + COPY_PAUSE;
            let (path, before) = (root.join("journal"), copy_problem.clone());
            std::thread::spawn(move || {
                let problem = journal::back_up(&path).err().unwrap_or_default();
                let mut before = before.lock().unwrap_or_else(|e| e.into_inner());
                // Told once, not every hour. The service goes on, but its next start may fail.
                if !problem.is_empty() && *before != problem {
                    let text = format!("no new copy of the journal: {problem}");
                    tell(Level::Error, &text);
                    let words = ["--app-name=Batchli", "--urgency=critical", "Batchli's journal has a problem", &text];
                    let _ = call_within(10, "notify-send", &words);
                }
                *before = problem;
            });
        }
        // Jobs are measured often enough to see a short peak; an idle service sleeps longer.
        let pause = if service.busy() && trouble.is_empty() { 0.25 } else { 1.0 };
        let first = match requests.recv_timeout(Duration::from_secs_f64(pause)) {
            Ok(wake) => Some(wake),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return Err("the socket has closed".into()),
        };
        for wake in first.into_iter().chain(requests.try_iter()) {
            let Wake::Request(request) = wake else { continue };
            match service.handle(&request.message, computer::now()) {
                Answer::Now(m) => drop(request.reply.send(m)),
                Answer::Later(w) => waiters.push((w, request.reply)),
            }
        }
        let room = Room { memory_available: computer::memory("MemAvailable")?, disk_free: computer::disk_free(&root)? };
        let result = service.tick(room, computer::now());
        // The same trouble is told once, not four times a second.
        let now_wrong = result.err().unwrap_or_default();
        if now_wrong != trouble {
            match now_wrong.as_str() {
                "" => tell(Level::Warning, "works again"),
                problem => tell(Level::Error, problem),
            }
            trouble = now_wrong;
        }
        waiters.retain(|(w, reply)| match service.waited(w, computer::now()) {
            Some(m) => {
                let _ = reply.send(m);
                false
            }
            None => true,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::testing::Folder;

    #[test]
    fn a_message_ends_at_the_empty_line() {
        let m = Message::new("run").with("arg", "a\n\nb").with("x", "é");
        let text = m.encode() + "rest";
        assert_eq!(receive(text.as_bytes()).unwrap(), m);
    }

    #[test]
    fn incomplete_messages_are_errors() {
        for text in ["", "run\n", "run\na=1\n", "run\na=1", "\n"] {
            assert!(receive(text.as_bytes()).is_err(), "{text:?}");
        }
    }

    #[test]
    fn a_folder_has_one_service() {
        let f = Folder::new();
        let first = lock(&f.0).unwrap();
        assert!(lock(&f.0).is_err());
        drop(first);
        assert!(lock(&f.0).is_ok());
    }

    #[test]
    fn a_closed_connection_is_noticed() {
        let (a, b) = UnixStream::pair().unwrap();
        assert!(!gone(&a));
        drop(b);
        assert!(gone(&a));
    }

    #[test]
    fn a_request_gets_its_answer() {
        let (client, server) = UnixStream::pair().unwrap();
        let (sender, requests) = channel::<Wake>();
        let worker = std::thread::spawn(move || serve(server, sender));
        (&client).write_all(Message::new("status").encode().as_bytes()).unwrap();
        let Wake::Request(request) = requests.recv().unwrap() else { panic!("no request") };
        assert_eq!(request.message.verb, "status");
        request.reply.send(Message::new("fine")).unwrap();
        assert_eq!(receive(&client).unwrap().verb, "fine");
        worker.join().unwrap();
    }

    #[test]
    fn nonsense_gets_an_error_not_silence() {
        let (client, server) = UnixStream::pair().unwrap();
        let (sender, _requests) = channel::<Wake>();
        let worker = std::thread::spawn(move || serve(server, sender));
        (&client).write_all(b"run\nnonsense\n\n").unwrap();
        assert_eq!(receive(&client).unwrap().get("error"), Some("bad_request"));
        worker.join().unwrap();
    }
}
