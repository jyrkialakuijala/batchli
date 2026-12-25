//! A thread that ends tentative jobs before memory runs out.
//!
//! The service looks at its jobs a few times each second, and sometimes waits for the disk or for systemd. Eight threads can
//! take 11 GiB in one second. So this thread does nothing else than watch the free memory. It looks more often the less is
//! left, and it ends jobs by itself, through their control groups. The kernel also wakes it when programs stall for want of
//! memory: this tells of shortages that the amount of free memory hides, such as file cache that is in constant use.
//! The kernel looks for stalls only once in 2 seconds for ordinary users, which is too late to be the only sign.

use crate::computer::{meminfo, needed_memory, stalled};
use std::fs::File;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// No program is expected to take memory faster than this, in bytes per second: about twice what was measured.
const FASTEST: f64 = 20.0 * (1u64 << 30) as f64;
/// Seconds between two looks at the free memory.
const SHORTEST: f64 = 0.005;
const LONGEST: f64 = 0.1;
const PRESSURE: &str = "/proc/pressure/memory";
/// Wake up when all tasks stalled for `STALLED` within `WINDOW`, in seconds. The kernel wants microseconds, and a 0 at the end.
const STALLED: f64 = 0.2;
const WINDOW: f64 = 2.0;
const STALL: &[u8] = b"full 200000 2000000\0";

type Key = (u64, u32);

#[derive(Clone, Debug, PartialEq)]
pub struct Watched {
    pub key: Key,
    /// Its control group.
    pub group: PathBuf,
    /// It is on its way out already.
    pub ending: bool,
}

/// A job that was ended here.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shot {
    pub key: Key,
    pub used: u64,
    pub memory_available: u64,
    /// The kernel told of a stall, although more than the least amount was free.
    pub stalled: bool,
}

#[derive(Default)]
struct Work {
    /// The jobs that may be ended, the youngest first.
    jobs: Vec<Watched>,
    shots: Vec<Shot>,
    closed: bool,
}

#[derive(Default)]
struct Shared {
    work: Mutex<Work>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Work> {
        self.work.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct Guard {
    shared: Arc<Shared>,
    thread: JoinHandle<()>,
}

/// Seconds until the next look: not even the fastest program can use up what is left above the least amount before.
fn pause(available: u64, least: u64) -> f64 {
    (available.saturating_sub(least) as f64 / FASTEST).clamp(SHORTEST, LONGEST)
}

/// The next job to end. `jobs` tells for each whether it is ending, and what it uses: that much will be free soon.
fn choose(available: u64, least: u64, stalled: bool, jobs: &[(bool, u64)]) -> Option<usize> {
    let coming: u64 = jobs.iter().filter(|j| j.0).map(|j| j.1).sum();
    let short = available.saturating_add(coming) < least;
    // Jobs also stall at their own caps, which does not matter to others: so only when little is left.
    let stalled = stalled && coming == 0 && available < least.saturating_mul(2);
    if short || stalled { jobs.iter().position(|j| !j.0) } else { None }
}

fn used(job: &Watched) -> u64 {
    std::fs::read_to_string(job.group.join("memory.stat")).map_or(0, |s| needed_memory(&s))
}

/// The kernel ends all processes of the group at once.
fn kill(job: &Watched) -> bool {
    File::options().write(true).open(job.group.join("cgroup.kill")).and_then(|mut f| f.write_all(b"1")).is_ok()
}

/// End as many as needed. Returns whether any was ended.
fn relieve(shared: &Shared, available: u64, least: u64, stalled: bool) -> bool {
    let mut lock = shared.lock();
    let Work { jobs, shots, .. } = &mut *lock;
    let mut state: Vec<(bool, u64)> = jobs.iter().map(|j| (j.ending, used(j))).collect();
    let before = shots.len();
    while let Some(i) = choose(available, least, stalled && shots.len() == before, &state) {
        state[i].0 = true;
        // One that cannot be ended may not have started yet. The next look finds it again.
        if kill(&jobs[i]) {
            jobs[i].ending = true;
            shots.push(Shot { key: jobs[i].key, used: state[i].1, memory_available: available, stalled: available >= least });
        } else {
            state[i].1 = 0;
        }
    }
    shots.len() > before
}

/// The kernel sometimes tells of a stall when there was none, for example soon after it was asked. So its own count of the
/// time that all tasks stalled must have grown too.
struct Stalls {
    file: File,
    /// That count in seconds, more than one window ago and later.
    older: f64,
    newer: f64,
    at: Instant,
}

impl Stalls {
    /// Ask the kernel to tell. If it does not, the free memory is still watched.
    fn new() -> Option<Self> {
        let mut file = File::options().read(true).write(true).open(PRESSURE).ok()?;
        file.write_all(STALL).ok()?;
        let total = Self::total();
        Some(Stalls { file, older: total, newer: total, at: Instant::now() })
    }

    fn total() -> f64 {
        std::fs::read_to_string(PRESSURE).ok().and_then(|t| stalled(&t, "full")).unwrap_or(0.0)
    }

    /// Remember the count once in each window.
    fn count(&mut self) {
        if self.at.elapsed().as_secs_f64() >= WINDOW {
            (self.older, self.newer, self.at) = (self.newer, Self::total(), Instant::now());
        }
    }

    /// Sleep, but not through a stall. Returns whether there was one.
    fn sleep(&mut self, seconds: f64) -> bool {
        self.count();
        let mut fd = libc::pollfd { fd: self.file.as_raw_fd(), events: libc::POLLPRI, revents: 0 };
        // SAFETY: `fd` is one valid record, and the file stays open during the call.
        let n = unsafe { libc::poll(&mut fd, 1, (seconds * 1000.0).ceil() as libc::c_int) };
        let told = n > 0 && fd.revents & libc::POLLPRI != 0;
        if n != 0 && !told {
            // An error would return at once, again and again.
            std::thread::sleep(Duration::from_secs_f64(seconds));
        }
        told && real(self.older, Self::total())
    }
}

fn real(before: f64, now: f64) -> bool {
    now - before >= STALLED
}

fn watch(shared: &Shared, least: u64, available: &dyn Fn() -> Option<u64>, wake: &dyn Fn()) {
    let mut stalls = Stalls::new();
    let mut stalled = false;
    loop {
        {
            let mut lock = shared.lock();
            while lock.jobs.is_empty() && !lock.closed {
                lock = shared.changed.wait(lock).unwrap_or_else(PoisonError::into_inner);
            }
            if lock.closed {
                return;
            }
        }
        // Without this number nobody can guard: the end of this thread turns tentative starts off.
        let Some(free) = available() else { return };
        if (free < least || stalled) && relieve(shared, free, least, stalled) {
            wake();
        }
        let seconds = pause(free, least);
        stalled = match &mut stalls {
            Some(s) => s.sleep(seconds),
            None => {
                std::thread::sleep(Duration::from_secs_f64(seconds));
                false
            }
        };
    }
}

/// The first lines of /proc/meminfo contain it. The file stays open, so that a look takes only microseconds.
fn meter() -> std::io::Result<impl Fn() -> Option<u64> + Send + 'static> {
    let file = File::open("/proc/meminfo")?;
    Ok(move || {
        let mut text = [0; 256];
        let n = file.read_at(&mut text, 0).ok()?;
        meminfo(std::str::from_utf8(&text[..n]).ok()?, "MemAvailable")
    })
}

impl Guard {
    /// Jobs are ended when less than `least` is available. `wake` tells the service about it.
    pub fn new(least: u64, wake: impl Fn() + Send + 'static) -> Result<Self, String> {
        let available = meter().map_err(|e| format!("/proc/meminfo: {e}"))?;
        Self::with(least, available, wake)
    }

    fn with(least: u64, available: impl Fn() -> Option<u64> + Send + 'static, wake: impl Fn() + Send + 'static) -> Result<Self, String> {
        let shared = Arc::new(Shared::default());
        let theirs = shared.clone();
        let thread = std::thread::Builder::new().name("guard".into()).spawn(move || watch(&theirs, least, &available, &wake));
        Ok(Guard { shared, thread: thread.map_err(|e| format!("cannot guard the memory: {e}"))? })
    }

    /// Watch these jobs instead of the earlier ones, the youngest first. False if nobody watches.
    pub fn watch(&self, mut jobs: Vec<Watched>) -> bool {
        let mut work = self.shared.lock();
        // The service may not know yet what was ended here just now.
        for j in &mut jobs {
            j.ending |= work.jobs.iter().any(|old| old.ending && old.group == j.group);
        }
        work.jobs = jobs;
        self.shared.changed.notify_all();
        !self.thread.is_finished()
    }

    /// The jobs that were ended since the last call.
    pub fn shots(&self) -> Vec<Shot> {
        std::mem::take(&mut self.shared.lock().shots)
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.shared.lock().closed = true;
        self.shared.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::testing::Folder;
    use std::sync::atomic::{AtomicU64, Ordering};

    const G: u64 = 1 << 30;

    #[test]
    fn it_looks_often_enough_for_the_fastest_program() {
        let least = 12 * G;
        assert_eq!((pause(100 * G, least), pause(least, least), pause(0, least)), (LONGEST, SHORTEST, SHORTEST));
        for left in [G / 2, G, 2 * G] {
            assert!(pause(least + left, least) * FASTEST <= left as f64 * 1.001);
        }
    }

    #[test]
    fn it_ends_as_few_as_possible_and_the_youngest_first() {
        let least = 12 * G;
        let jobs = [(false, G), (false, 3 * G)];
        assert_eq!(choose(12 * G, least, false, &jobs), None);
        assert_eq!(choose(11 * G, least, false, &jobs), Some(0));
        assert_eq!(choose(11 * G, least, false, &[(true, G), (false, 3 * G)]), None, "its memory comes");
        assert_eq!(choose(10 * G, least, false, &[(true, G), (false, 3 * G)]), Some(1));
        assert_eq!(choose(0, least, false, &[(true, G)]), None);
        assert_eq!(choose(20 * G, least, true, &jobs), Some(0), "a stall, and little is left");
        assert_eq!(choose(30 * G, least, true, &jobs), None, "a job stalls at its own cap");
        assert_eq!(choose(20 * G, least, true, &[(true, G), (false, G)]), None, "one at a time");
    }

    fn job(folder: &Folder, item: u32, used: u64) -> Watched {
        let group = folder.0.join(item.to_string());
        std::fs::create_dir_all(&group).unwrap();
        std::fs::write(group.join("memory.stat"), format!("anon {used}\n")).unwrap();
        std::fs::write(group.join("cgroup.kill"), "").unwrap();
        Watched { key: (1, item), group, ending: false }
    }

    #[test]
    fn jobs_go_at_once_when_memory_is_short_and_only_once() {
        let folder = Folder::new();
        let free = Arc::new(AtomicU64::new(50 * G));
        let (theirs, (sender, woken)) = (free.clone(), std::sync::mpsc::channel());
        let guard = Guard::with(12 * G, move || Some(theirs.load(Ordering::Relaxed)), move || sender.send(()).unwrap_or(())).unwrap();
        // The youngest has not got a control group yet.
        let mut jobs: Vec<Watched> = (0..4).map(|i| job(&folder, i, G)).collect();
        std::fs::remove_dir_all(&jobs[0].group).unwrap();
        assert!(guard.watch(jobs.clone()));
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(guard.shots(), []);
        free.store(10 * G + G / 2, Ordering::Relaxed);
        let start = Instant::now();
        woken.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(start.elapsed() < Duration::from_secs(1), "{:?}", start.elapsed());
        let keys: Vec<Key> = guard.shots().iter().map(|s| s.key).collect();
        assert_eq!(keys, [(1, 1), (1, 2)]);
        let killed = |i: u32| std::fs::read_to_string(folder.0.join(format!("{i}/cgroup.kill"))).unwrap() == "1";
        assert!(killed(1) && killed(2) && !killed(3));
        // The service repeats its list before it knows.
        jobs.remove(0);
        assert!(guard.watch(jobs));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(guard.shots(), []);
    }

    #[test]
    fn a_stall_must_be_in_the_count_of_the_kernel() {
        assert!(!real(3101.9, 3101.9) && !real(3101.9, 3102.0) && real(3101.9, 3102.15));
        assert_eq!(STALL, format!("full {} {}\0", STALLED * 1e6, WINDOW * 1e6).as_bytes());
        // Older kernels do not have this file.
        if let Some(mut s) = Stalls::new() {
            let start = Instant::now();
            s.sleep(0.02);
            assert!(start.elapsed() < Duration::from_secs(1));
        }
    }

    #[test]
    fn it_tells_when_it_cannot_see_the_memory() {
        let folder = Folder::new();
        let guard = Guard::with(G, || None, || ()).unwrap();
        guard.watch(vec![job(&folder, 1, G)]);
        let end = Instant::now() + Duration::from_secs(5);
        while guard.watch(vec![job(&folder, 1, G)]) {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(meter().unwrap()().unwrap() > 0);
    }
}
