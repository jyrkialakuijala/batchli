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

/// CPU time of a control group in seconds.
pub fn cpu_seconds(stat: &str) -> f64 {
    let usage = stat.lines().find_map(|l| l.strip_prefix("usage_usec ")?.trim().parse::<f64>().ok());
    usage.unwrap_or(0.0) * 1e-6
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn cpu_time() {
        assert_eq!(cpu_seconds("usage_usec 1500000\nuser_usec 1\n"), 1.5);
        assert_eq!(cpu_seconds(""), 0.0);
    }
}
