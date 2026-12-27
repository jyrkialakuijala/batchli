//! Why an attempt ended, and what happens next. The one table of outcomes (DESIGN.md, 5.5).

use crate::estimate::LEAST_CAP;
use crate::message::Message;
use std::fmt;
use std::str::FromStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Cause {
    Ok,
    Error,
    MemoryCap,
    Timeout,
    StoppedEarly,
    NeedsRoom,
    Lost,
    Suspect,
    TooLarge,
    OnRequest,
    NotStarted,
    /// Its own output reached the limit.
    LogLimit,
    /// The disk was nearly full, and this job had written the most.
    DiskShort,
}

const NAMES: [(Cause, &str); 13] = [
    (Cause::Ok, "ok"),
    (Cause::Error, "error"),
    (Cause::MemoryCap, "memory_cap"),
    (Cause::Timeout, "timeout"),
    (Cause::StoppedEarly, "stopped_early"),
    (Cause::NeedsRoom, "needs_room"),
    (Cause::Lost, "lost"),
    (Cause::Suspect, "suspect"),
    (Cause::TooLarge, "too_large"),
    (Cause::OnRequest, "on_request"),
    (Cause::NotStarted, "not_started"),
    (Cause::LogLimit, "log_limit"),
    (Cause::DiskShort, "disk"),
];

impl fmt::Display for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(NAMES.iter().find(|(c, _)| c == self).map_or("?", |(_, n)| n))
    }
}

impl FromStr for Cause {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        NAMES.iter().find(|(_, n)| *n == s).map(|(c, _)| *c).ok_or_else(|| format!("no cause {s:?}"))
    }
}

/// The names of the signals 1 to 31 on Linux.
const SIGNALS: [&str; 31] = [
    "HUP", "INT", "QUIT", "ILL", "TRAP", "ABRT", "BUS", "FPE", "KILL", "USR1", "SEGV", "USR2", "PIPE", "ALRM", "TERM", "STKFLT",
    "CHLD", "CONT", "STOP", "TSTP", "TTIN", "TTOU", "URG", "XCPU", "XFSZ", "VTALRM", "PROF", "WINCH", "IO", "PWR", "SYS",
];

/// A signal by its name, such as `SIGKILL`.
pub fn signal_name(signal: i32) -> String {
    let name = usize::try_from(signal).ok().and_then(|s| SIGNALS.get(s.checked_sub(1)?));
    name.map_or_else(|| format!("signal {signal}"), |n| format!("SIG{n}"))
}

/// How the program itself ended: by a signal, or with an exit code.
pub fn push_end(m: &mut Message, code: Option<i32>, signal: Option<i32>) {
    match signal {
        Some(s) => m.push("signal", signal_name(s)),
        None => m.push_some("exit", code),
    }
}

/// What is known when an attempt has ended.
#[derive(Clone, Copy, Debug, Default)]
pub struct Evidence {
    /// The exit code, if the program ended by itself.
    pub exit: Option<i32>,
    pub memory_kill: bool,
    pub timed_out: bool,
    pub rebooted: bool,
    /// Why the service itself ended it. This counts before everything else.
    pub ended_by_us: Option<Cause>,
    /// It ended by a signal that nobody here sent.
    pub signalled: bool,
}

pub fn classify(e: &Evidence) -> Cause {
    match e {
        // A program that finished before our signal arrived has finished.
        Evidence { exit: Some(0), .. } => Cause::Ok,
        Evidence { ended_by_us: Some(cause), .. } => *cause,
        Evidence { memory_kill: true, .. } => Cause::MemoryCap,
        Evidence { timed_out: true, .. } => Cause::Timeout,
        Evidence { exit: Some(75), .. } => Cause::StoppedEarly,
        Evidence { exit: Some(_), .. } => Cause::Error,
        Evidence { rebooted: true, .. } => Cause::Suspect,
        Evidence { signalled: true, .. } => Cause::Error,
        _ => Cause::Lost,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Next {
    Complete,
    /// Back to the queue, with this cap if it must be a particular one.
    Again { cap: Option<u64> },
    Failed(Cause),
}

/// Facts about the job, for `next`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Facts {
    /// The same command may be run twice.
    pub restartable: bool,
    /// Attempts already spent on errors and timeouts, this one included, and how many repetitions were asked for.
    pub errors: u32,
    pub retries: u32,
    /// How often the computer went down during this item, this time included.
    pub suspicions: u32,
    pub progress: bool,
    pub cap: u64,
    /// The largest need seen for this program, and the most memory that its project may use.
    pub largest: u64,
    pub most: u64,
}

/// The cap after one that was too small.
pub fn larger_cap(cap: u64, largest: u64, most: u64) -> u64 {
    cap.saturating_mul(2).max((largest as f64 * 1.2) as u64).max(LEAST_CAP).min(most)
}

pub fn next(cause: Cause, f: &Facts) -> Next {
    let again = |cap| if f.restartable { Next::Again { cap } } else { Next::Failed(cause) };
    match cause {
        Cause::Ok => Next::Complete,
        Cause::Error | Cause::Timeout if f.errors <= f.retries => again(None),
        Cause::Error | Cause::Timeout | Cause::TooLarge => Next::Failed(cause),
        // It would only fill the disk again. `retry` repeats it once the reason is fixed.
        Cause::LogLimit | Cause::DiskShort => Next::Failed(cause),
        Cause::MemoryCap if !f.restartable => Next::Failed(cause),
        Cause::MemoryCap if f.cap >= f.most => Next::Failed(Cause::TooLarge),
        Cause::MemoryCap => Next::Again { cap: Some(larger_cap(f.cap, f.largest, f.most)) },
        Cause::StoppedEarly if f.progress => again(None),
        Cause::StoppedEarly => Next::Failed(cause),
        Cause::Suspect if f.suspicions >= 2 => Next::Failed(cause),
        Cause::NeedsRoom | Cause::Lost | Cause::Suspect => again(None),
        // The run is held, so the item waits until `resume`.
        Cause::OnRequest => Next::Again { cap: None },
        Cause::NotStarted if f.errors <= f.retries.max(2) => Next::Again { cap: None },
        Cause::NotStarted => Next::Failed(cause),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signals_have_names() {
        let names = [1, 9, 11, 15, 31].map(signal_name);
        assert_eq!(names, ["SIGHUP", "SIGKILL", "SIGSEGV", "SIGTERM", "SIGSYS"]);
        assert_eq!([0, -1, 34].map(signal_name), ["signal 0", "signal -1", "signal 34"]);
    }
    const G: u64 = 1 << 30;

    fn item() -> Facts {
        Facts { restartable: true, cap: G, most: 100 * G, ..Facts::default() }
    }

    #[test]
    fn names_round_trip() {
        for (cause, name) in NAMES {
            assert_eq!(cause.to_string(), name);
            assert_eq!(name.parse::<Cause>().unwrap(), cause);
        }
        assert!("x".parse::<Cause>().is_err());
    }

    #[test]
    fn what_fills_the_disk_is_not_repeated() {
        for cause in [Cause::LogLimit, Cause::DiskShort] {
            assert_eq!(next(cause, &Facts { retries: 5, ..item() }), Next::Failed(cause));
        }
    }

    #[test]
    fn evidence() {
        let none = Evidence::default();
        for (evidence, cause) in [
            (Evidence { exit: Some(0), ..none }, Cause::Ok),
            (Evidence { exit: Some(1), ..none }, Cause::Error),
            (Evidence { exit: Some(75), ..none }, Cause::StoppedEarly),
            (Evidence { memory_kill: true, ..none }, Cause::MemoryCap),
            (Evidence { memory_kill: true, exit: Some(137), ..none }, Cause::MemoryCap),
            (Evidence { timed_out: true, signalled: true, ..none }, Cause::Timeout),
            (Evidence { signalled: true, ..none }, Cause::Error),
            (Evidence { rebooted: true, ..none }, Cause::Suspect),
            (Evidence { rebooted: true, exit: Some(3), ..none }, Cause::Error),
            (none, Cause::Lost),
        ] {
            assert_eq!(classify(&evidence), cause, "{evidence:?}");
        }
    }

    #[test]
    fn our_own_reason_counts_first() {
        let e = Evidence { ended_by_us: Some(Cause::NeedsRoom), exit: Some(1), memory_kill: true, ..Evidence::default() };
        assert_eq!(classify(&e), Cause::NeedsRoom);
    }

    #[test]
    fn work_that_finished_anyway_is_kept() {
        let e = Evidence { ended_by_us: Some(Cause::OnRequest), exit: Some(0), ..Evidence::default() };
        assert_eq!(classify(&e), Cause::Ok);
    }

    #[test]
    fn success_completes() {
        assert_eq!(next(Cause::Ok, &item()), Next::Complete);
        assert_eq!(next(Cause::Ok, &Facts::default()), Next::Complete);
    }

    #[test]
    fn errors_are_repeated_only_on_request() {
        assert_eq!(next(Cause::Error, &Facts { errors: 1, ..item() }), Next::Failed(Cause::Error));
        let f = Facts { retries: 2, ..item() };
        assert_eq!(next(Cause::Error, &Facts { errors: 2, ..f }), Next::Again { cap: None });
        assert_eq!(next(Cause::Timeout, &Facts { errors: 3, ..f }), Next::Failed(Cause::Timeout));
    }

    #[test]
    fn a_memory_kill_doubles_the_cap() {
        assert_eq!(next(Cause::MemoryCap, &item()), Next::Again { cap: Some(2 * G) });
        let big = Facts { largest: 10 * G, ..item() };
        assert_eq!(next(Cause::MemoryCap, &big), Next::Again { cap: Some(12 * G) });
    }

    #[test]
    fn the_cap_ends_at_what_the_project_may_use() {
        let f = Facts { cap: 60 * G, ..item() };
        assert_eq!(next(Cause::MemoryCap, &f), Next::Again { cap: Some(100 * G) });
        assert_eq!(next(Cause::MemoryCap, &Facts { cap: 100 * G, ..f }), Next::Failed(Cause::TooLarge));
    }

    #[test]
    fn repeated_memory_kills_end() {
        let (mut f, mut steps) = (item(), 0);
        while let Next::Again { cap: Some(cap) } = next(Cause::MemoryCap, &f) {
            assert!(cap > f.cap);
            f.cap = cap;
            steps += 1;
        }
        assert!(steps < 10);
    }

    #[test]
    fn a_single_command_is_never_repeated_by_surprise() {
        let f = Facts { restartable: false, ..item() };
        for cause in [Cause::MemoryCap, Cause::Lost, Cause::Suspect, Cause::NeedsRoom] {
            assert_eq!(next(cause, &f), Next::Failed(cause));
        }
    }

    #[test]
    fn items_survive_what_is_not_their_fault() {
        for cause in [Cause::Lost, Cause::NeedsRoom, Cause::Suspect] {
            assert_eq!(next(cause, &Facts { suspicions: 1, ..item() }), Next::Again { cap: None });
        }
        assert_eq!(next(Cause::Suspect, &Facts { suspicions: 2, ..item() }), Next::Failed(Cause::Suspect));
    }

    #[test]
    fn stopping_early_needs_progress() {
        assert_eq!(next(Cause::StoppedEarly, &item()), Next::Failed(Cause::StoppedEarly));
        assert_eq!(next(Cause::StoppedEarly, &Facts { progress: true, ..item() }), Next::Again { cap: None });
    }

    #[test]
    fn stopped_work_waits_for_resume() {
        assert_eq!(next(Cause::OnRequest, &Facts::default()), Next::Again { cap: None });
    }

    #[test]
    fn what_cannot_start_is_tried_a_few_times() {
        let f = Facts::default();
        assert_eq!(next(Cause::NotStarted, &Facts { errors: 2, ..f }), Next::Again { cap: None });
        assert_eq!(next(Cause::NotStarted, &Facts { errors: 3, ..f }), Next::Failed(Cause::NotStarted));
    }
}
