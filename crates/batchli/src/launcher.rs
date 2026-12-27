//! Everything that touches control groups is behind `Launcher`. The real one asks the user's systemd manager.

use crate::alive;
use crate::computer::{cpu_seconds, held_memory, needed_memory};
use crate::guard::{Guard, Shot, Watched};
use crate::job::Record;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::Mutex;
use std::time::Duration;

/// Jobs that are started at the same time. systemd handles the requests one after another, but each takes several steps,
/// and to wait for each job in turn would take most of the time of a run with short items.
const STARTERS: usize = 8;
/// Seconds between the request to stop and the kill.
pub const GRACE: u32 = 30;
/// Seconds that systemd has for an answer. Usually it takes a few hundredths of one.
const PATIENCE: u32 = 60;

#[derive(Clone, Debug, PartialEq)]
pub struct Launch {
    pub unit: String,
    /// The folder of the attempt, which contains the order.
    pub folder: PathBuf,
    pub cap: u64,
    /// Above this use the kernel slows it down, until `limit` decides.
    pub brake: Option<u64>,
    pub timeout: Option<f64>,
    /// If the kernel must choose among the jobs, it takes this one.
    pub tentative: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Observation {
    /// `held` also counts what a program has locked, but nothing that the kernel can take back.
    Running { memory: u64, held: u64, cpu: f64 },
    Ended(End),
    /// systemd did not answer, which says nothing about the job.
    Unknown(String),
}

/// New limits for a running job. Without a brake it runs at full speed up to its cap.
#[derive(Clone, Debug, PartialEq)]
pub struct Limit {
    pub unit: String,
    pub cap: u64,
    pub brake: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct End {
    /// The program's own end, if its first process lived to record it.
    pub record: Option<Record>,
    pub memory_kill: bool,
    pub timed_out: bool,
}

pub trait Launcher {
    /// Start all of these, and tell for each whether it worked.
    fn start(&mut self, launches: &[Launch]) -> Vec<Result<(), String>>;
    fn observe(&mut self, unit: &str, folder: &Path) -> Observation;
    /// Change the limits of running jobs, and tell for each whether it worked.
    fn limit(&mut self, limits: &[Limit]) -> Vec<Result<(), String>>;
    /// Ask it to end, and kill it after `GRACE`.
    fn stop(&mut self, unit: &str) -> Result<(), String>;
    fn kill(&mut self, unit: &str) -> Result<(), String>;
    /// End these tentative jobs, run, item, unit and whether it is ending, as soon as memory is short, the youngest first.
    /// They need not have started yet. False if nobody can watch the memory.
    fn watch(&mut self, jobs: &[((u64, u32), String, bool)]) -> bool;
    /// The jobs that were ended for this since the last call.
    fn shots(&mut self) -> Vec<Shot>;
    /// The outcomes are on disk; nothing about these units is needed any more.
    fn forget(&mut self, units: &[String]);
}

pub struct Systemd {
    /// The program that contains `batchlid job`.
    program: PathBuf,
    slice: String,
    /// The control group of the slice, once it is known. Those of the jobs are inside.
    group: Option<PathBuf>,
    guard: Option<Guard>,
}

/// Do something with each element on several threads. The results are in the order of the elements.
fn in_parallel<T: Sync, R: Send>(all: &[T], threads: usize, work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let results: Mutex<Vec<Option<R>>> = Mutex::new(all.iter().map(|_| None).collect());
    let queue = Mutex::new(all.iter().enumerate());
    let worker = || loop {
        let Some((i, element)) = queue.lock().ok().and_then(|mut q| q.next()) else { return };
        let result = work(element);
        if let Ok(mut r) = results.lock() {
            r[i] = Some(result);
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..threads.min(all.len()) {
            // Without another thread, this one does all the work.
            let _ = std::thread::Builder::new().spawn_scoped(scope, worker);
        }
        worker();
    });
    results.into_inner().map(|r| r.into_iter().flatten().collect()).unwrap_or_default()
}

/// Kill a child that has not been waited for. Without a descriptor its number must do: it stays reserved until then.
fn end_process(process: Option<&OwnedFd>, number: libc::pid_t) {
    // SAFETY: both calls take plain numbers. The descriptor is open, and no further information is passed.
    unsafe {
        match process {
            Some(p) => drop(libc::syscall(libc::SYS_pidfd_send_signal, p.as_raw_fd(), libc::SIGKILL, std::ptr::null::<libc::siginfo_t>(), 0)),
            None => drop(libc::kill(number, libc::SIGKILL)),
        }
    }
}

/// Run a program for at most so many seconds. Nothing if that was not enough, or if it was killed: then what it was asked
/// to do may still happen.
pub fn call_within(seconds: u32, program: &str, words: &[&str]) -> Result<Option<String>, String> {
    let wrong = |e: std::io::Error| format!("{program}: {e}");
    let child = Command::new(program).args(words).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(wrong)?;
    // This names the process also when its number is used again. An error if too many files are open, for example.
    let number = child.id() as libc::pid_t;
    // SAFETY: both calls take and return plain numbers, and the descriptor is used only while `process` lives.
    let process = unsafe {
        let fd = libc::syscall(libc::SYS_pidfd_open, number, 0) as libc::c_int;
        (fd >= 0).then(|| OwnedFd::from_raw_fd(fd))
    };
    let (ended, end) = channel::<()>();
    let out = std::thread::scope(|scope| {
        scope.spawn(|| {
            let end = end;
            if let Err(RecvTimeoutError::Timeout) = end.recv_timeout(Duration::from_secs(seconds.into())) {
                end_process(process.as_ref(), number);
            }
        });
        let out = child.wait_with_output();
        drop(ended);
        out
    });
    // The main loop waits for this, so it is not stuck.
    alive::works();
    let out = out.map_err(wrong)?;
    if out.status.success() {
        Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()))
    } else if out.status.code().is_none() {
        Ok(None)
    } else {
        Err(format!("{program}: {}", String::from_utf8_lossy(&out.stderr).trim()))
    }
}

fn call(program: &str, words: &[&str]) -> Result<String, String> {
    call_within(PATIENCE, program, words)?.ok_or_else(|| format!("{program}: no answer within {PATIENCE} s"))
}

/// The value of one property in the output of `systemctl show`.
fn property<'a>(text: &'a str, key: &str) -> &'a str {
    text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=')).unwrap_or("")
}

impl Systemd {
    pub fn new(program: PathBuf, slice: &str) -> Self {
        Systemd { program, slice: slice.to_string(), group: None, guard: None }
    }

    pub fn guard(&mut self, guard: Guard) {
        self.guard = Some(guard);
    }

    /// Cap all jobs together, so that even a mistake in the service cannot use up the computer.
    pub fn cap_all(&self, memory: u64) -> Result<(), String> {
        call("systemctl", &["--user", "start", &self.slice])?;
        let max = format!("MemoryMax={memory}");
        call("systemctl", &["--user", "set-property", "--runtime", &self.slice, &max, "MemorySwapMax=0"]).map(drop)
    }

    fn words(&self, launch: &Launch) -> Vec<String> {
        let mut words: Vec<String> =
            ["--user", "--quiet", "--expand-environment=no", "--service-type=exec"].map(String::from).to_vec();
        words.push(format!("--unit={}", launch.unit));
        words.push(format!("--slice={}", self.slice));
        let mut set = |p: String| words.extend(["-p".to_string(), p]);
        set(format!("MemoryMax={}", launch.cap));
        if let Some(brake) = launch.brake {
            set(format!("MemoryHigh={brake}"));
        }
        for p in ["MemorySwapMax=0", "OOMPolicy=kill", "TasksMax=4096", "KillMode=control-group"] {
            set(p.into());
        }
        set(format!("OOMScoreAdjust={}", if launch.tentative { 1000 } else { 500 }));
        // Without this, large runs would push older evidence out of the system journal. Memory kills are still told.
        set("LogLevelMax=notice".into());
        set(format!("TimeoutStopSec={GRACE}"));
        if let Some(timeout) = launch.timeout {
            set(format!("RuntimeMaxSec={timeout:.3}"));
        }
        words.extend(["--".into(), self.program.display().to_string(), "job".into(), launch.folder.display().to_string()]);
        words
    }

    fn group(&mut self, unit: &str) -> Option<PathBuf> {
        if self.group.is_none() {
            let text = call("systemctl", &["--user", "show", &self.slice, "-p", "ControlGroup"]).ok()?;
            let group = property(&text, "ControlGroup").trim_start_matches('/');
            self.group = (!group.is_empty()).then(|| Path::new("/sys/fs/cgroup").join(group));
        }
        self.group.as_ref().map(|g| g.join(unit))
    }
}

impl Launcher for Systemd {
    fn start(&mut self, launches: &[Launch]) -> Vec<Result<(), String>> {
        let this = &*self;
        in_parallel(launches, STARTERS, |launch| {
            let words = this.words(launch);
            // Without an answer it may have started or not. It counts as started: the next round finds out, and a second
            // attempt beside a running one would be worse.
            call_within(PATIENCE, "systemd-run", &words.iter().map(String::as_str).collect::<Vec<_>>()).map(drop)
        })
    }

    fn observe(&mut self, unit: &str, folder: &Path) -> Observation {
        let record = Record::read(folder);
        if record.as_ref().is_some_and(|r| r.exit == Some(0)) {
            return Observation::Ended(End { record, ..End::default() });
        }
        if record.is_none() {
            let stat = self.group(unit).and_then(|g| Some((g.clone(), std::fs::read_to_string(g.join("memory.stat")).ok()?)));
            if let Some((group, stat)) = stat {
                let cpu = std::fs::read_to_string(group.join("cpu.stat")).unwrap_or_default();
                let current = std::fs::read_to_string(group.join("memory.current")).unwrap_or_default();
                return Observation::Running { memory: needed_memory(&stat), held: held_memory(&current, &stat), cpu: cpu_seconds(&cpu) };
            }
        }
        // It did not end well, or its group is gone: ask why.
        let shown = call("systemctl", &["--user", "show", unit, "-p", "ActiveState", "-p", "Result"]);
        let text = match shown {
            Ok(text) => text,
            Err(e) => return Observation::Unknown(e),
        };
        // A job tells that it has ended just before its first process does. Until that is gone, systemd may not know yet
        // whether memory or time was the reason.
        let state = property(&text, "ActiveState");
        if matches!(state, "active" | "activating") || (record.is_none() && state == "deactivating") {
            return Observation::Running { memory: 0, held: 0, cpu: 0.0 };
        }
        let result = property(&text, "Result");
        // The record may have been written since the first look.
        let record = Record::read(folder);
        Observation::Ended(End { record, memory_kill: result == "oom-kill", timed_out: result == "timeout" })
    }

    fn limit(&mut self, limits: &[Limit]) -> Vec<Result<(), String>> {
        // Through systemd, which would otherwise restore its own numbers some time later.
        in_parallel(limits, STARTERS, |l| {
            let brake = l.brake.map_or("infinity".to_string(), |b| b.to_string());
            let (max, high) = (format!("MemoryMax={}", l.cap), format!("MemoryHigh={brake}"));
            call("systemctl", &["--user", "set-property", "--runtime", &l.unit, &max, &high]).map(drop)
        })
    }

    fn stop(&mut self, unit: &str) -> Result<(), String> {
        call("systemctl", &["--user", "stop", "--no-block", unit]).map(drop)
    }

    fn kill(&mut self, unit: &str) -> Result<(), String> {
        call("systemctl", &["--user", "kill", "--signal=KILL", unit]).map(drop)
    }

    fn watch(&mut self, jobs: &[((u64, u32), String, bool)]) -> bool {
        let of = |(key, unit, ending): &((u64, u32), String, bool)| Some(Watched { key: *key, group: self.group(unit)?, ending: *ending });
        let watched: Vec<Watched> = jobs.iter().filter_map(of).collect();
        watched.len() == jobs.len() && self.guard.as_ref().is_some_and(|g| g.watch(watched))
    }

    fn shots(&mut self) -> Vec<Shot> {
        self.guard.as_ref().map(Guard::shots).unwrap_or_default()
    }

    fn forget(&mut self, units: &[String]) {
        // Failed units stay until they are reset. For the others this is an error without consequences.
        for some in units.chunks(1000) {
            let words = ["--user", "reset-failed"].into_iter().chain(some.iter().map(String::as_str));
            let _ = call("systemctl", &words.collect::<Vec<_>>());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_that_does_not_answer_is_given_up() {
        let start = std::time::Instant::now();
        assert_eq!(call_within(1, "sleep", &["20"]), Ok(None));
        assert!(start.elapsed().as_secs() < 10);
        assert_eq!(call_within(5, "echo", &["a b"]), Ok(Some("a b\n".into())));
        assert!(call_within(5, "false", &[]).is_err() && call("no-such-program", &[]).is_err());
    }

    #[test]
    fn a_program_can_be_ended_without_a_descriptor() {
        use std::os::unix::process::ExitStatusExt;
        let mut child = Command::new("sleep").arg("20").spawn().unwrap();
        end_process(None, child.id() as libc::pid_t);
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    }

    #[test]
    fn every_job_has_a_hard_cap_and_no_swap() {
        let systemd = Systemd::new("/x/batchlid".into(), "batchli.slice");
        let mut launch = Launch { unit: "u.service".into(), folder: "/a b/$x".into(), cap: 123, brake: Some(110), timeout: None, tentative: false };
        let words = systemd.words(&launch);
        for p in ["MemoryMax=123", "MemoryHigh=110", "MemorySwapMax=0", "OOMPolicy=kill", "LogLevelMax=notice", "--expand-environment=no", "--slice=batchli.slice"] {
            assert!(words.iter().any(|w| w == p), "{p}");
        }
        assert_eq!(words[words.len() - 4..], ["--", "/x/batchlid", "job", "/a b/$x"]);
        assert!(!words.iter().any(|w| w.starts_with("RuntimeMaxSec")));
        assert!(words.contains(&"OOMScoreAdjust=500".to_string()));
        launch.tentative = true;
        assert!(systemd.words(&launch).contains(&"OOMScoreAdjust=1000".to_string()));
        launch.timeout = Some(1.5);
        assert!(systemd.words(&launch).contains(&"RuntimeMaxSec=1.500".to_string()));
    }

    #[test]
    fn work_in_parallel_keeps_its_order() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for (count, threads) in [(0, 8), (1, 8), (3, 8), (100, 8), (5, 1)] {
            let all: Vec<usize> = (0..count).collect();
            let done = AtomicUsize::new(0);
            let results = in_parallel(&all, threads, |&i| {
                done.fetch_add(1, Ordering::Relaxed);
                i * 2
            });
            assert_eq!(results, all.iter().map(|i| i * 2).collect::<Vec<_>>());
            assert_eq!(done.into_inner(), count, "each once");
        }
        // Two that wait for each other can only end when they run at the same time.
        let barrier = std::sync::Barrier::new(2);
        in_parallel(&[1, 2], 2, |_| drop(barrier.wait()));
    }

    #[test]
    fn a_job_that_could_not_start_does_not_hide_the_others() {
        let results = in_parallel(&["true", "false", "true"], 3, |p| call(p, &[]).map(drop));
        assert_eq!(results.iter().map(Result::is_ok).collect::<Vec<_>>(), [true, false, true]);
    }

    #[test]
    fn properties() {
        let text = "ActiveState=failed\nResult=oom-kill\n";
        assert_eq!((property(text, "Result"), property(text, "Active"), property(text, "X")), ("oom-kill", "", ""));
    }
}
