//! Everything that touches control groups is behind `Launcher`. The real one asks the user's systemd manager.

use crate::computer::{cpu_seconds, needed_memory};
use crate::job::Record;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Seconds between the request to stop and the kill.
pub const GRACE: u32 = 30;

#[derive(Clone, Debug, PartialEq)]
pub struct Launch {
    pub unit: String,
    /// The folder of the attempt, which contains the order.
    pub folder: PathBuf,
    pub cap: u64,
    pub timeout: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Observation {
    Running { memory: u64, cpu: f64 },
    Ended(End),
    /// systemd did not answer, which says nothing about the job.
    Unknown(String),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct End {
    /// The program's own end, if its first process lived to record it.
    pub record: Option<Record>,
    pub memory_kill: bool,
    pub timed_out: bool,
}

pub trait Launcher {
    fn start(&mut self, launch: &Launch) -> Result<(), String>;
    fn observe(&mut self, unit: &str, folder: &Path) -> Observation;
    /// Ask it to end, and kill it after `GRACE`.
    fn stop(&mut self, unit: &str) -> Result<(), String>;
    fn kill(&mut self, unit: &str) -> Result<(), String>;
    /// The outcome is on disk; nothing about the unit is needed any more.
    fn forget(&mut self, unit: &str);
}

pub struct Systemd {
    /// The program that contains `batchlid job`.
    program: PathBuf,
    slice: String,
    groups: HashMap<String, PathBuf>,
}

fn call(program: &str, words: &[&str]) -> Result<String, String> {
    let out = Command::new(program).args(words).stdin(Stdio::null()).output().map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!("{program}: {}", String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// The value of one property in the output of `systemctl show`.
fn property<'a>(text: &'a str, key: &str) -> &'a str {
    text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=')).unwrap_or("")
}

impl Systemd {
    pub fn new(program: PathBuf, slice: &str) -> Self {
        Systemd { program, slice: slice.to_string(), groups: HashMap::new() }
    }

    /// Cap all jobs together, so that even a mistake in the service cannot use more than the pool.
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
        for p in ["MemorySwapMax=0", "OOMPolicy=kill", "OOMScoreAdjust=500", "TasksMax=4096", "KillMode=control-group"] {
            set(p.into());
        }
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
        if let Some(path) = self.groups.get(unit) {
            return Some(path.clone());
        }
        let text = call("systemctl", &["--user", "show", unit, "-p", "ControlGroup"]).ok()?;
        let group = property(&text, "ControlGroup").trim_start_matches('/');
        if group.is_empty() {
            return None;
        }
        let path = Path::new("/sys/fs/cgroup").join(group);
        self.groups.insert(unit.to_string(), path.clone());
        Some(path)
    }
}

impl Launcher for Systemd {
    fn start(&mut self, launch: &Launch) -> Result<(), String> {
        let words = self.words(launch);
        call("systemd-run", &words.iter().map(String::as_str).collect::<Vec<_>>()).map(drop)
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
                return Observation::Running { memory: needed_memory(&stat), cpu: cpu_seconds(&cpu) };
            }
        }
        // It did not end well, or its group is gone: ask why.
        let shown = call("systemctl", &["--user", "show", unit, "-p", "ActiveState", "-p", "Result"]);
        let text = match shown {
            Ok(text) => text,
            Err(e) => return Observation::Unknown(e),
        };
        if record.is_none() && matches!(property(&text, "ActiveState"), "active" | "activating" | "deactivating") {
            return Observation::Running { memory: 0, cpu: 0.0 };
        }
        let result = property(&text, "Result");
        // The record may have been written since the first look.
        let record = Record::read(folder);
        Observation::Ended(End { record, memory_kill: result == "oom-kill", timed_out: result == "timeout" })
    }

    fn stop(&mut self, unit: &str) -> Result<(), String> {
        call("systemctl", &["--user", "stop", "--no-block", unit]).map(drop)
    }

    fn kill(&mut self, unit: &str) -> Result<(), String> {
        call("systemctl", &["--user", "kill", "--signal=KILL", unit]).map(drop)
    }

    fn forget(&mut self, unit: &str) {
        self.groups.remove(unit);
        // Failed units stay until they are reset. For the others this is an error without consequences.
        let _ = call("systemctl", &["--user", "reset-failed", unit]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_job_has_a_hard_cap_and_no_swap() {
        let systemd = Systemd::new("/x/batchlid".into(), "batchli.slice");
        let mut launch = Launch { unit: "u.service".into(), folder: "/a b/$x".into(), cap: 123, timeout: None };
        let words = systemd.words(&launch);
        for p in ["MemoryMax=123", "MemorySwapMax=0", "OOMPolicy=kill", "LogLevelMax=notice", "--expand-environment=no", "--slice=batchli.slice"] {
            assert!(words.iter().any(|w| w == p), "{p}");
        }
        assert_eq!(words[words.len() - 4..], ["--", "/x/batchlid", "job", "/a b/$x"]);
        assert!(!words.iter().any(|w| w.starts_with("RuntimeMaxSec")));
        launch.timeout = Some(1.5);
        assert!(systemd.words(&launch).contains(&"RuntimeMaxSec=1.500".to_string()));
    }

    #[test]
    fn properties() {
        let text = "ActiveState=failed\nResult=oom-kill\n";
        assert_eq!((property(text, "Result"), property(text, "Active"), property(text, "X")), ("oom-kill", "", ""));
    }
}
