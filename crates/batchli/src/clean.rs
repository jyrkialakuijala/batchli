//! Deletes what nobody needs any more. The outputs of finished items are deleted only on request.
//!
//! What goes is first renamed into `<root>/trash`, which takes no time, and a thread of low priority deletes it. The
//! service itself must never wait for the deletion of a million files: it protects the computer.

use crate::files::{at, disk_size};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;

/// What stays when the files of a run are deleted.
const KEPT: [&str; 3] = ["log", "log.1", "results.tsv"];
/// The files of an attempt besides its output. `order` is last: an attempt without it is finished with.
const LOGS: [&str; 5] = ["stdout", "stderr", "reports", "exit", "order"];

/// Look through one run that has ended. Times are in seconds since 1970; attempts that began later are left alone.
#[derive(Clone, Debug, PartialEq)]
pub struct Task {
    pub run: u64,
    pub folder: PathBuf,
    pub outputs_before: f64,
    pub logs_before: f64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Done {
    pub run: u64,
    pub failed_outputs: u64,
    pub logs: u64,
    pub size: u64,
}

pub fn trash(root: &Path) -> PathBuf {
    root.join("trash")
}

/// Put a folder away for deletion, and tell whether something is in the trash now. What does not exist is no problem.
pub fn discard(root: &Path, path: &Path) -> bool {
    // Most scratch folders are empty.
    if fs::remove_dir(path).is_ok() || fs::symlink_metadata(path).is_err() {
        return false;
    }
    let renamed = set_aside(root, path).is_ok();
    if !renamed {
        // Perhaps the disk is full, and a rename may need space.
        let _ = fs::remove_dir_all(path);
    }
    renamed
}

fn set_aside(root: &Path, path: &Path) -> Result<PathBuf, String> {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let folder = trash(root);
    at(&folder, fs::create_dir_all(&folder))?;
    let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let target = folder.join(format!("{time}-{}", COUNT.fetch_add(1, Ordering::Relaxed)));
    at(path, fs::rename(path, &target))?;
    Ok(target)
}

/// Let two folders change their names, in one step.
fn exchange(a: &Path, b: &Path) -> std::io::Result<()> {
    let name = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(std::io::Error::other);
    let (a, b) = (name(a)?, name(b)?);
    // SAFETY: both names end with 0 and live until the call returns.
    let result = unsafe { libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), libc::RENAME_EXCHANGE) };
    if result == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

/// Where the next contents of a run's folder are prepared, and where the old ones are for a moment. Not in the trash, which
/// another thread may empty at any time.
fn beside(folder: &Path) -> PathBuf {
    folder.with_file_name(format!(".{}.new", folder.file_name().unwrap_or_default().to_string_lossy()))
}

/// Replace the folder by one that has only the kept files. They are in it at every moment, also if this is interrupted.
fn keep_only(folder: &Path) -> std::io::Result<()> {
    let new = beside(folder);
    fs::create_dir(&new)?;
    for name in KEPT.iter().filter(|n| folder.join(n).exists()) {
        fs::hard_link(folder.join(name), new.join(name))?;
    }
    exchange(&new, folder)
}

/// Delete the files of a run, except its log and its table of results. Tells whether there were any.
pub fn delete_run(root: &Path, folder: &Path) -> Result<bool, String> {
    // What an interrupted deletion has left. The folder itself has the kept files in any case.
    let left = beside(folder);
    let found = left.exists();
    discard(root, &left);
    let entries: Vec<_> = match fs::read_dir(folder) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(found),
        entries => at(folder, entries.and_then(Iterator::collect))?,
    };
    if entries.iter().all(|e| KEPT.iter().any(|k| e.file_name() == *k)) {
        return Ok(found);
    }
    let exchanged = keep_only(folder).is_ok();
    // The old contents, or what could be prepared.
    discard(root, &left);
    if !exchanged {
        // On a full disk: slower, but it needs no space.
        for e in entries.iter().filter(|e| !KEPT.iter().any(|k| e.file_name() == *k)) {
            at(&e.path(), fs::remove_dir_all(e.path()))?;
        }
    }
    Ok(true)
}

/// Put away the program versions that `needed` does not name.
pub fn programs(root: &Path, needed: impl Fn(&str) -> bool) -> Vec<String> {
    let mut gone = Vec::new();
    for entry in fs::read_dir(root.join("programs")).into_iter().flatten().flatten() {
        let hash = entry.file_name().to_string_lossy().into_owned();
        if !needed(&hash) {
            discard(root, &entry.path());
            gone.push(hash);
        }
    }
    gone
}

/// The folders in a folder. Links to folders are not followed.
fn folders(path: &Path) -> impl Iterator<Item = PathBuf> {
    let entries = fs::read_dir(path).into_iter().flatten().flatten();
    entries.filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path())
}

fn is_attempt(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    name.strip_prefix('a').is_some_and(|n| n.parse::<u32>().is_ok())
}

fn old_files(task: &Task) -> Done {
    let mut done = Done { run: task.run, ..Done::default() };
    for item in folders(&task.folder) {
        for attempt in folders(&item).filter(|a| is_attempt(a)) {
            // The order is written at the start. An attempt without one is just being prepared, or was cleaned before.
            let Ok(began) = fs::metadata(attempt.join("order")).and_then(|m| m.modified()) else { continue };
            let began = began.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
            let partial = attempt.join("output.partial");
            if began < task.outputs_before.max(task.logs_before) && partial.is_dir() {
                let size = disk_size(&partial);
                if fs::remove_dir_all(&partial).is_ok() {
                    done.size += size;
                    done.failed_outputs += 1;
                }
            }
            if began < task.logs_before {
                for file in LOGS.map(|n| attempt.join(n)) {
                    // As long as something is left, `order` stays, so that the next round tries again.
                    if file.ends_with("order") && (partial.is_dir() || LOGS[..4].iter().any(|n| attempt.join(n).exists())) {
                        break;
                    }
                    let size = fs::metadata(&file).map_or(0, |m| std::os::unix::fs::MetadataExt::blocks(&m) * 512);
                    if fs::remove_file(&file).is_ok() {
                        done.size += size;
                        done.logs += u64::from(file.ends_with("order"));
                    }
                }
                // These succeed only when nothing is left, such as an output.
                let _ = fs::remove_dir(attempt.join("output"));
                let _ = fs::remove_dir(&attempt);
            }
        }
        let _ = fs::remove_dir(&item);
    }
    done
}

fn low_priority() {
    // SAFETY: both calls take only numbers. On Linux they concern the calling thread.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
        // Class 3, idle: the disk serves everybody else first.
        libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13);
    }
}

/// The thread that deletes, one at a time.
#[derive(Default)]
pub struct Cleaner {
    thread: Option<JoinHandle<Vec<Done>>>,
}

impl Cleaner {
    pub fn busy(&self) -> bool {
        self.thread.is_some()
    }

    /// Empty the trash and carry out the tasks. Only when it is not busy. Tells whether that has begun.
    pub fn start(&mut self, root: &Path, tasks: Vec<Task>) -> bool {
        let trash = trash(root);
        let work = move || {
            low_priority();
            let _ = fs::remove_dir_all(&trash);
            tasks.iter().map(old_files).filter(|d| d.failed_outputs + d.logs > 0).collect()
        };
        self.thread = std::thread::Builder::new().name("cleaner".into()).spawn(work).ok();
        self.busy()
    }

    /// What was deleted, once that is done.
    pub fn finished(&mut self) -> Vec<Done> {
        match self.thread.take_if(|t| t.is_finished()) {
            Some(thread) => thread.join().unwrap_or_default(),
            None => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::testing::Folder;

    /// An attempt that began at this time.
    fn attempt(folder: &Path, began: u64, partial: bool) {
        fs::create_dir_all(folder.join(if partial { "output.partial" } else { "output" })).unwrap();
        fs::write(folder.join(if partial { "output.partial/f" } else { "output/f" }), "x").unwrap();
        for name in ["stdout", "stderr", "exit", "order"] {
            fs::write(folder.join(name), "text").unwrap();
        }
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(began);
        fs::File::options().write(true).open(folder.join("order")).unwrap().set_modified(time).unwrap();
    }
    fn task(folder: &Path, outputs_before: f64, logs_before: f64) -> Task {
        Task { run: 1, folder: folder.into(), outputs_before, logs_before }
    }
    fn names(folder: &Path) -> Vec<String> {
        let mut all: Vec<String> = fs::read_dir(folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        all.sort();
        all
    }

    #[test]
    fn failed_outputs_go_first_then_logs_and_finished_outputs_never() {
        let f = Folder::new();
        attempt(&f.0.join("good/a1"), 100, false);
        attempt(&f.0.join("bad/a1"), 100, true);
        attempt(&f.0.join("bad/a2"), 200, true);
        fs::write(f.0.join("log"), "kept").unwrap();
        let done = old_files(&task(&f.0, 150.0, 50.0));
        assert_eq!((done.failed_outputs, done.logs), (1, 0));
        assert!(done.size > 0);
        assert_eq!(names(&f.0.join("bad/a1")), ["exit", "order", "stderr", "stdout"]);
        assert!(f.0.join("bad/a2/output.partial/f").exists(), "a newer attempt");
        let done = old_files(&task(&f.0, 150.0, 150.0));
        assert_eq!((done.failed_outputs, done.logs), (0, 2));
        assert_eq!(names(&f.0.join("bad")), ["a2"]);
        assert_eq!(names(&f.0.join("good/a1")), ["output"]);
        assert_eq!(names(&f.0.join("good/a1/output")), ["f"]);
        assert_eq!(names(&f.0), ["bad", "good", "log"]);
        assert_eq!(old_files(&task(&f.0, 150.0, 150.0)), Done { run: 1, ..Done::default() }, "nothing twice");
    }

    #[test]
    fn logs_that_are_kept_shorter_take_the_failed_output_with_them() {
        let f = Folder::new();
        attempt(&f.0.join("bad/a1"), 100, true);
        assert_eq!(old_files(&task(&f.0, 0.0, 150.0)).failed_outputs, 1);
        assert!(!f.0.join("bad").exists());
    }

    #[test]
    fn what_is_being_prepared_or_kept_by_the_item_stays() {
        let f = Folder::new();
        fs::create_dir_all(f.0.join("x/a1/output.partial")).unwrap();
        fs::create_dir_all(f.0.join("x/state")).unwrap();
        fs::write(f.0.join("x/state/checkpoint"), "x").unwrap();
        old_files(&task(&f.0, 1e12, 1e12));
        assert!(f.0.join("x/a1/output.partial").exists() && f.0.join("x/state/checkpoint").exists());
    }

    #[test]
    fn links_are_not_followed() {
        let (f, other) = (Folder::new(), Folder::new());
        attempt(&other.0.join("a1"), 100, true);
        std::os::unix::fs::symlink(&other.0, f.0.join("item")).unwrap();
        attempt(&f.0.join("x/a1"), 100, true);
        std::os::unix::fs::symlink(&other.0, f.0.join("x/a1/output.partial/link")).unwrap();
        old_files(&task(&f.0, 1e12, 1e12));
        assert!(other.0.join("a1/output.partial/f").exists() && other.0.join("a1/order").exists());
        assert!(!f.0.join("x").exists());
    }

    #[test]
    fn a_deleted_run_keeps_its_log_and_table() {
        let f = Folder::new();
        let folder = f.0.join("projects/p/x/g1");
        attempt(&folder.join("item/a1"), 100, false);
        for name in KEPT {
            fs::write(folder.join(name), name).unwrap();
        }
        assert!(delete_run(&f.0, &folder).unwrap());
        assert_eq!(names(&folder), KEPT);
        assert_eq!(fs::read_to_string(folder.join("log")).unwrap(), "log");
        assert_eq!(names(&f.0.join("trash")).len(), 1);
        assert!(!delete_run(&f.0, &folder).unwrap(), "nothing left");
        assert!(!delete_run(&f.0, &f.0.join("none")).unwrap());
    }

    #[test]
    fn an_interrupted_deletion_loses_nothing_that_is_kept() {
        for step in ["prepared", "partly prepared", "exchanged"] {
            let f = Folder::new();
            let folder = f.0.join("projects/p/x/g1");
            attempt(&folder.join("item/a1"), 100, false);
            let kept = ["log", "log.1", "results.tsv"];
            for name in kept {
                fs::write(folder.join(name), format!("text of {name}")).unwrap();
            }
            if step == "exchanged" {
                keep_only(&folder).unwrap();
            } else {
                fs::create_dir(beside(&folder)).unwrap();
                for name in &kept[..if step == "prepared" { 3 } else { 1 }] {
                    fs::hard_link(folder.join(name), beside(&folder).join(name)).unwrap();
                }
            }
            let good = || kept.iter().all(|n| fs::read_to_string(folder.join(n)).is_ok_and(|t| t == format!("text of {n}")));
            assert!(good(), "{step}");
            assert!(delete_run(&f.0, &folder).unwrap(), "{step}");
            fs::remove_dir_all(f.0.join("trash")).unwrap();
            assert!(good() && names(&folder) == kept && names(folder.parent().unwrap()) == ["g1"], "{step}");
        }
    }

    /// Take away or give back the right to change a folder. Root may always, so these tests need another user.
    fn allow(folder: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(folder, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_folder_that_cannot_be_read_is_not_clean() {
        let f = Folder::new();
        let folder = f.0.join("g1");
        attempt(&folder.join("item/a1"), 100, false);
        allow(&folder, 0o300);
        let result = delete_run(&f.0, &folder);
        allow(&folder, 0o700);
        assert!(result.unwrap_err().contains("g1"));
        assert!(folder.join("item/a1/output/f").exists());
    }

    #[test]
    fn what_could_not_be_deleted_is_tried_again() {
        let f = Folder::new();
        let a = f.0.join("bad/a1");
        attempt(&a, 100, true);
        fs::create_dir(a.join("output.partial/deep")).unwrap();
        fs::write(a.join("output.partial/deep/f"), "x").unwrap();
        allow(&a.join("output.partial/deep"), 0o500);
        let done = old_files(&task(&f.0, 150.0, 150.0));
        allow(&a.join("output.partial/deep"), 0o700);
        assert_eq!((done.failed_outputs, done.logs), (0, 0));
        assert!(a.join("order").exists());
        let done = old_files(&task(&f.0, 150.0, 150.0));
        assert_eq!((done.failed_outputs, done.logs), (1, 1));
        assert!(!f.0.join("bad").exists());
    }

    #[test]
    fn a_run_is_deleted_also_without_a_place_for_the_trash() {
        let f = Folder::new();
        let folder = f.0.join("g1");
        attempt(&folder.join("item/a1"), 100, false);
        fs::write(folder.join("log"), "kept").unwrap();
        fs::write(f.0.join("trash"), "in the way").unwrap();
        assert!(delete_run(&f.0, &folder).unwrap());
        assert_eq!(names(&folder), ["log"]);
        attempt(&f.0.join("tmp"), 100, false);
        assert!(!discard(&f.0, &f.0.join("tmp")));
        assert!(!f.0.join("tmp").exists());
    }

    #[test]
    fn only_needed_programs_stay() {
        let f = Folder::new();
        for hash in ["aa", "bb"] {
            fs::create_dir_all(f.0.join("programs").join(hash)).unwrap();
            fs::write(f.0.join("programs").join(hash).join("prog"), "x").unwrap();
        }
        assert_eq!(programs(&f.0, |h| h == "bb"), ["aa"]);
        assert_eq!(names(&f.0.join("programs")), ["bb"]);
    }

    #[test]
    fn the_thread_empties_the_trash_and_tells_what_it_did() {
        let f = Folder::new();
        attempt(&f.0.join("g1/x/a1"), 100, true);
        attempt(&f.0.join("old"), 100, true);
        assert!(discard(&f.0, &f.0.join("old")) && !discard(&f.0, &f.0.join("old")));
        let mut cleaner = Cleaner::default();
        assert!(cleaner.start(&f.0, vec![task(&f.0.join("g1"), 1e12, 0.0), task(&f.0.join("none"), 1e12, 0.0)]));
        let mut done = Vec::new();
        for _ in 0..1000 {
            done = cleaner.finished();
            if !cleaner.busy() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(done.len(), 1, "nothing is told about runs without old files");
        assert_eq!((done[0].run, done[0].failed_outputs), (1, 1));
        assert!(!f.0.join("trash").exists() && !cleaner.busy());
    }
}
