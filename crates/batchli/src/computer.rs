//! Measurements of this computer.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

pub fn boot() -> Result<String, String> {
    let path = "/proc/sys/kernel/random/boot_id";
    std::fs::read_to_string(path).map(|s| s.trim().to_string()).map_err(|e| format!("{path}: {e}"))
}

/// A line of /proc/meminfo, in bytes.
pub fn meminfo(text: &str, key: &str) -> Option<u64> {
    let rest = text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))?;
    rest.trim().strip_suffix("kB")?.trim().parse::<u64>().ok().map(|k| k * 1024)
}

pub fn memory(key: &str) -> Result<u64, String> {
    let text = std::fs::read_to_string("/proc/meminfo").map_err(|e| e.to_string())?;
    meminfo(&text, key).ok_or_else(|| format!("/proc/meminfo has no {key}"))
}

/// Bytes that an ordinary user can still write there.
pub fn disk_free(path: &Path) -> Result<u64, String> {
    let name = CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    // SAFETY: `name` ends with 0, and `info` is valid memory for one statvfs record.
    let info = unsafe {
        let mut info: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(name.as_ptr(), &mut info) != 0 {
            return Err(format!("{}: {}", path.display(), std::io::Error::last_os_error()));
        }
        info
    };
    Ok(info.f_bavail as u64 * info.f_frsize as u64)
}

/// Memory of a control group that the kernel cannot reclaim. File cache does not count.
pub fn needed_memory(stat: &str) -> u64 {
    let get = |key: &str| -> u64 {
        stat.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix(' ')?.trim().parse().ok()).unwrap_or(0)
    };
    (get("anon") + get("shmem") + get("kernel")).saturating_sub(get("slab_reclaimable"))
}

/// Memory of a control group without what the kernel can take back at any time. `current` is its `memory.current`. Unlike
/// `needed_memory`, this includes files that a program has locked in memory.
pub fn held_memory(current: &str, stat: &str) -> u64 {
    let get = |key: &str| -> u64 {
        stat.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix(' ')?.trim().parse().ok()).unwrap_or(0)
    };
    let free = get("active_file") + get("inactive_file") + get("slab_reclaimable");
    current.trim().parse::<u64>().unwrap_or(0).saturating_sub(free)
}

/// CPU time of a control group in seconds.
pub fn cpu_seconds(stat: &str) -> f64 {
    let usage = stat.lines().find_map(|l| l.strip_prefix("usage_usec ")?.trim().parse::<f64>().ok());
    usage.unwrap_or(0.0) * 1e-6
}

/// Seconds since the computer started: CPU time that all programs used, and time in which work was held up by a shortage.
/// Older kernels do not tell about shortages.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Load {
    pub busy: Option<f64>,
    /// At least one task waited for a CPU.
    pub cpu: Option<f64>,
    /// All tasks waited for memory, or for the disk.
    pub memory: Option<f64>,
    pub io: Option<f64>,
}

/// From the first line of /proc/stat, in units of the kernel's clock.
fn busy(stat: &str) -> Option<f64> {
    let numbers: Vec<f64> = stat.lines().next()?.strip_prefix("cpu ")?.split_whitespace().map_while(|w| w.parse().ok()).collect();
    // user, nice, system, idle, iowait, irq, softirq, steal. Guests are already in the first two.
    (numbers.len() >= 8).then(|| numbers[..3].iter().chain(&numbers[5..8]).sum())
}

/// From a file in /proc/pressure. `kind` is `some` or `full`.
pub fn stalled(text: &str, kind: &str) -> Option<f64> {
    let line = text.lines().find(|l| l.starts_with(kind))?;
    line.rsplit_once("total=")?.1.trim().parse::<f64>().ok().map(|us| us * 1e-6)
}

pub fn load() -> Load {
    // SAFETY: sysconf has no preconditions.
    let clock = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
    let pressure = |name: &str, kind: &str| stalled(&read(&format!("/proc/pressure/{name}")), kind);
    Load {
        busy: busy(&read("/proc/stat")).map(|b| b / clock),
        cpu: pressure("cpu", "some"),
        memory: pressure("memory", "full"),
        io: pressure("io", "full"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locked_files_are_held_and_file_cache_is_not() {
        let stat = "anon 100\nfile 900\nkernel 30\ninactive_file 300\nactive_file 200\nunevictable 400\nslab_reclaimable 10\n";
        assert_eq!((held_memory("1030\n", stat), needed_memory(stat)), (520, 120));
        assert_eq!((held_memory("", stat), held_memory("5", "")), (0, 5));
    }

    #[test]
    fn meminfo_lines() {
        let text = "MemTotal:       1000 kB\nMemAvailable:    500 kB\nHugePages_Total:       0\n";
        assert_eq!(meminfo(text, "MemAvailable"), Some(512_000));
        assert_eq!(meminfo(text, "Mem"), None);
        assert_eq!(meminfo(text, "HugePages_Total"), None);
    }

    #[test]
    fn this_computer_can_be_measured() {
        assert!(memory("MemTotal").unwrap() >= memory("MemAvailable").unwrap());
        assert!(disk_free(Path::new("/")).is_ok());
        assert!(disk_free(Path::new("/no/such/folder")).is_err());
        assert_eq!(boot().unwrap().len(), 36);
        assert!(now() > 1.7e9);
    }

    #[test]
    fn file_cache_does_not_count_as_needed() {
        let stat = "anon 100\nfile 5000\nkernel 30\nshmem 7\nslab_reclaimable 10\nanon_thp 999\n";
        assert_eq!(needed_memory(stat), 127);
        assert_eq!(needed_memory(""), 0);
    }

    #[test]
    fn load_of_the_computer() {
        assert_eq!(busy("cpu  1 2 4 1000 1000 8 16 32 64 64\ncpu0 1\n"), Some(63.0));
        assert_eq!((busy(""), busy("cpu  1 2")), (None, None));
        let text = "some avg10=1.0 avg60=1.0 avg300=1.4 total=2500000\nfull avg10=0.00 avg60=0.0 avg300=0.0 total=500000\n";
        assert_eq!((stalled(text, "some"), stalled(text, "full"), stalled("", "full")), (Some(2.5), Some(0.5), None));
        assert!(load().busy.unwrap() > 0.0);
    }

    #[test]
    fn cpu_time() {
        assert_eq!(cpu_seconds("usage_usec 1500000\nuser_usec 1\n"), 1.5);
        assert_eq!(cpu_seconds(""), 0.0);
    }
}
