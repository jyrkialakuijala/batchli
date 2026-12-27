//! The append-only journal: the only truth about the queue. Each line starts with a hash of the rest.

use crate::files::{at, sync_folder, write_whole};
use batchli_core::event::Event;
use batchli_core::hash::hash64;
use batchli_core::message::Message;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

pub struct Journal {
    file: File,
    path: PathBuf,
    /// Bytes that are complete and on disk.
    length: u64,
    /// Set when a failed write could not be undone. Then nothing more may be written.
    broken: bool,
    /// Space that is given up when the disk is full, so that ends and stops can still be recorded.
    reserve: PathBuf,
    /// What was wrong when it was opened.
    pub notice: Option<String>,
    #[cfg(test)]
    failing: bool,
}

/// Room for the ends of tens of thousands of jobs.
const RESERVE: i64 = 16 << 20;

fn is_full(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ENOSPC | libc::EDQUOT))
}

/// Try once more after giving up the reserve, if the disk is full.
fn with_reserve(reserve: &Path, mut write: impl FnMut() -> std::io::Result<()>) -> std::io::Result<()> {
    match write() {
        Err(e) if is_full(&e) && std::fs::remove_file(reserve).is_ok() => write(),
        other => other,
    }
}

fn line(event: &Event) -> String {
    let text = event.encode().encode_line();
    format!("{:016x}\t{text}\n", hash64(text.as_bytes()))
}

fn read_line(line: &str) -> Result<Event, String> {
    let (hash, text) = line.split_once('\t').ok_or("no hash")?;
    if hash != format!("{:016x}", hash64(text.as_bytes())) {
        return Err("the hash does not match".into());
    }
    Event::decode(&Message::decode_line(text)?)
}

/// All events in these bytes, and how many bytes they take. Something wrong at the very end is left out.
fn parse(bytes: &[u8], path: &Path) -> Result<(Vec<Event>, usize), String> {
    let (mut events, mut good, mut number) = (Vec::new(), 0usize, 0usize);
    while good < bytes.len() {
        number += 1;
        let end = bytes[good..].iter().position(|&b| b == b'\n').map(|i| good + i);
        let event = match end {
            None => Err("the line is not complete".to_string()),
            Some(end) => std::str::from_utf8(&bytes[good..end]).map_err(|e| e.to_string()).and_then(read_line),
        };
        match (event, end) {
            (Ok(event), Some(end)) => {
                events.push(event);
                good = end + 1;
            }
            (Err(e), Some(end)) if end + 1 < bytes.len() => {
                return Err(format!("{} is damaged in line {number}: {e}", path.display()));
            }
            _ => break,
        }
    }
    Ok((events, good))
}

/// The events so far, without changing anything. The service may write at the same time.
pub fn read(path: &Path) -> Result<Vec<Event>, String> {
    Ok(parse(&at(path, std::fs::read(path))?, path)?.0)
}

/// A second copy beside the journal, made now and then.
pub fn copy_path(path: &Path) -> PathBuf {
    path.with_extension("copy")
}

/// A path that does not exist yet, to keep something for people to look at.
fn aside(path: &Path, what: &str) -> PathBuf {
    let seconds = crate::computer::now() as u64;
    (seconds..).map(|n| path.with_extension(format!("{what}-{n}"))).find(|p| !p.exists()).unwrap_or_default()
}

/// Read the whole journal again and copy it. So damage of the disk is found while the last good copy still exists: a
/// damaged journal never replaces it.
pub fn back_up(path: &Path) -> Result<(), String> {
    let bytes = at(path, std::fs::read(path))?;
    let (_, good) = parse(&bytes, path)?;
    let copy = copy_path(path);
    let old = match std::fs::read(&copy) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        other => at(&copy, other)?,
    };
    if old.len() == good && old == bytes[..good] {
        return Ok(());
    }
    // Lines are only ever added. If this is another journal, somebody may still need the old one.
    let mut other = None;
    if !bytes[..good].starts_with(&old) {
        let kept = aside(path, "copy");
        at(&kept, std::fs::rename(&copy, &kept))?;
        other = Some(format!("{} does not continue its copy, which is now in {}", path.display(), kept.display()));
    }
    write_whole(&copy, &bytes[..good], true)?;
    other.map_or(Ok(()), Err)
}

/// Repair a damaged journal with the copy: up to its end the copy is right, and after that the journal. `check` tells
/// whether events can follow each other. Changes nothing unless the result is complete. Returns what was done.
pub fn repair(path: &Path, check: &dyn Fn(&[Event]) -> Result<(), String>) -> Result<String, String> {
    let bytes = at(path, std::fs::read(path))?;
    let sound = |b: &[u8]| parse(b, path).and_then(|(events, _)| check(&events).map(|()| events.len()));
    let problem = match sound(&bytes) {
        Ok(n) => return Ok(format!("nothing to repair: all {n} events are good")),
        Err(e) => e,
    };
    let copy = copy_path(path);
    let old = at(&copy, std::fs::read(&copy)).map_err(|e| format!("{problem}. There is no copy to repair it with: {e}"))?;
    let known = sound(&old).map_err(|e| format!("{problem}. The copy does not help: {e}"))?;
    let rest = bytes.get(old.len()..).ok_or_else(|| format!("{problem}. It is also shorter than its copy, {}, which has {known} good events", copy.display()))?;
    let whole = [&old, rest].concat();
    let n = sound(&whole).map_err(|e| {
        format!("{e}. This is newer than the copy, {}, which has {known} good events. Nothing was changed", copy.display())
    })?;
    let kept = aside(path, "damaged");
    write_whole(&kept, &bytes, true)?;
    write_whole(path, &whole, true)?;
    Ok(format!("repaired: all {n} events are good. The damaged journal is now in {}", kept.display()))
}

impl Journal {
    /// Read all events. A last line that was cut off by a power failure is removed: its event was never acted upon.
    /// Damage anywhere else is an error, because later events depend on it.
    pub fn open(path: &Path) -> Result<(Journal, Vec<Event>), String> {
        let mut file = at(path, OpenOptions::new().read(true).append(true).create(true).open(path))?;
        if let Some(folder) = path.parent() {
            sync_folder(folder)?;
        }
        let mut bytes = Vec::new();
        at(path, file.read_to_end(&mut bytes))?;
        let (events, good) = parse(&bytes, path)?;
        let mut notice = None;
        if good < bytes.len() {
            // Usually a power failure during the last write. Kept, because it could also be a damaged disk.
            let removed = path.with_extension("removed");
            let mut copy = at(&removed, OpenOptions::new().create(true).append(true).open(&removed))?;
            at(&removed, copy.write_all(&bytes[good..]))?;
            let size = bytes.len() - good;
            notice = Some(format!("the last {size} bytes of the journal were not valid. They are now in {}", removed.display()));
            at(path, file.set_len(good as u64).and_then(|()| file.sync_all()))?;
        }
        let reserve = path.with_extension("reserve");
        Ok((Journal { file, path: path.to_path_buf(), length: good as u64, broken: false, reserve, notice, #[cfg(test)] failing: false }, events))
    }

    #[cfg(test)]
    pub fn fail(&mut self, failing: bool) {
        self.failing = failing;
    }

    /// Set space aside for a full disk. Called when there is plenty.
    pub fn set_aside(&self) -> Result<(), String> {
        if self.reserve.exists() {
            return Ok(());
        }
        let file = at(&self.reserve, File::create(&self.reserve))?;
        // SAFETY: the descriptor is open while `file` lives.
        match unsafe { libc::posix_fallocate(file.as_raw_fd(), 0, RESERVE) } {
            0 => Ok(()),
            code => {
                let _ = std::fs::remove_file(&self.reserve);
                at(&self.reserve, Err(std::io::Error::from_raw_os_error(code)))
            }
        }
    }

    /// Append events and return when they are on disk. After an error nothing of them remains.
    pub fn append(&mut self, events: &[Event]) -> Result<(), String> {
        #[cfg(test)]
        if self.failing {
            return Err("no space left (test)".into());
        }
        if self.broken {
            return Err(format!("{} could not be repaired after a failed write", self.path.display()));
        }
        if events.is_empty() {
            return Ok(());
        }
        let text: String = events.iter().map(line).collect();
        let (file, length) = (&mut self.file, self.length);
        let mut first = true;
        let written = with_reserve(&self.reserve, || {
            if !std::mem::take(&mut first) {
                // Remove what the first try left.
                file.set_len(length)?;
            }
            file.write_all(text.as_bytes())?;
            file.sync_data()
        });
        if let Err(e) = written {
            let undone = self.file.set_len(self.length).and_then(|()| self.file.sync_data());
            self.broken = undone.is_err();
            let _ = self.file.seek(SeekFrom::End(0));
            return Err(format!("{}: {e}", self.path.display()));
        }
        self.length += text.len() as u64;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::testing::Folder;

    fn events(n: u64) -> Vec<Event> {
        (1..=n).map(|run| Event::Retried { run, by: "human".into(), time: run as f64 + 0.25 }).collect()
    }

    #[test]
    fn what_was_written_is_read() {
        let f = Folder::new();
        let path = f.0.join("j");
        let (mut j, old) = Journal::open(&path).unwrap();
        assert!(old.is_empty());
        j.append(&events(2)).unwrap();
        j.append(&[]).unwrap();
        j.append(&events(1)).unwrap();
        let (_, got) = Journal::open(&path).unwrap();
        assert_eq!(got, [events(2), events(1)].concat());
    }

    #[test]
    fn a_power_failure_at_any_byte_loses_only_the_last_event() {
        let f = Folder::new();
        let path = f.0.join("j");
        Journal::open(&path).unwrap().0.append(&events(3)).unwrap();
        let whole = std::fs::read(&path).unwrap();
        let ends: Vec<usize> = whole.iter().enumerate().filter(|(_, &b)| b == b'\n').map(|(i, _)| i + 1).collect();
        for cut in 0..=whole.len() {
            std::fs::write(&path, &whole[..cut]).unwrap();
            let seen = read(&path).unwrap();
            assert_eq!(std::fs::metadata(&path).unwrap().len(), cut as u64, "reading changes nothing");
            let (mut j, got) = Journal::open(&path).unwrap();
            let complete = ends.iter().filter(|&&e| e <= cut).count();
            assert_eq!(got, events(3)[..complete], "cut at {cut}");
            assert_eq!(seen, got);
            // The journal can be continued afterwards.
            j.append(&events(1)).unwrap();
            assert_eq!(Journal::open(&path).unwrap().1.len(), complete + 1);
        }
    }

    #[test]
    fn a_damaged_last_line_is_removed() {
        let f = Folder::new();
        let path = f.0.join("j");
        Journal::open(&path).unwrap().0.append(&events(2)).unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        let n = bytes.len();
        bytes[n - 3] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        let (j, got) = Journal::open(&path).unwrap();
        assert_eq!(got, events(1));
        assert!(j.notice.unwrap().contains("removed"));
        let line = bytes.iter().position(|&b| b == b'\n').unwrap() + 1;
        assert_eq!(std::fs::read(f.0.join("j.removed")).unwrap(), bytes[line..], "nothing is thrown away");
        assert!(Journal::open(&path).unwrap().0.notice.is_none());
    }

    #[test]
    fn the_reserve_is_used_only_when_the_disk_is_full() {
        let f = Folder::new();
        let (j, _) = Journal::open(&f.0.join("j")).unwrap();
        j.set_aside().unwrap();
        j.set_aside().unwrap();
        assert_eq!(std::fs::metadata(&j.reserve).unwrap().len(), RESERVE as u64);
        let full = |code| Err(std::io::Error::from_raw_os_error(code));
        assert!(with_reserve(&j.reserve, || full(libc::EIO)).is_err());
        assert!(j.reserve.exists());
        // A disk that is full as long as the reserve exists.
        let mut tries = 0;
        let write = || {
            tries += 1;
            if j.reserve.exists() { full(libc::ENOSPC) } else { Ok(()) }
        };
        with_reserve(&j.reserve, write).unwrap();
        assert_eq!(tries, 2);
        assert!(with_reserve(&j.reserve, || full(libc::ENOSPC)).is_err(), "it can be given up only once");
    }

    #[test]
    fn damage_in_the_middle_is_an_error_and_changes_nothing() {
        let f = Folder::new();
        let path = f.0.join("j");
        Journal::open(&path).unwrap().0.append(&events(3)).unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[20] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        let e = Journal::open(&path).err().unwrap();
        assert!(e.contains("line 1"), "{e}");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn the_copy_repairs_damage_and_nothing_else_replaces_it() {
        let f = Folder::new();
        let path = f.0.join("j");
        let good = |_: &[Event]| Ok(());
        let (mut j, _) = Journal::open(&path).unwrap();
        j.append(&events(3)).unwrap();
        back_up(&path).unwrap();
        let copied = std::fs::read(copy_path(&path)).unwrap();
        j.append(&events(2)).unwrap();
        let whole = std::fs::read(&path).unwrap();
        assert!(repair(&path, &good).unwrap().contains("nothing to repair"));

        // Any damaged byte of what was copied can be repaired, and events after the copy stay.
        for i in 0..copied.len() {
            let mut bytes = whole.clone();
            bytes[i] ^= 1;
            std::fs::write(&path, &bytes).unwrap();
            assert!(back_up(&path).unwrap_err().contains("damaged"));
            assert_eq!(std::fs::read(copy_path(&path)).unwrap(), copied);
            if i % 40 == 0 {
                assert!(repair(&path, &good).unwrap().contains("all 5 events"));
                assert_eq!(std::fs::read(&path).unwrap(), whole);
            }
        }

        // Newer damage, or events that contradict each other, change nothing.
        let mut bytes = whole.clone();
        bytes[copied.len() + 5] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        let e = repair(&path, &good).unwrap_err();
        assert!(e.contains("line 4") && e.contains("3 good events"), "{e}");
        assert!(repair(&path, &|_| Err("no".into())).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);

        // Another journal does not make the copy disappear.
        std::fs::write(&path, "").unwrap();
        let e = back_up(&path).unwrap_err();
        let kept = std::fs::read_dir(&f.0).unwrap().flatten().find(|x| x.file_name().to_string_lossy().starts_with("j.copy-")).unwrap();
        assert!(e.contains("does not continue"), "{e}");
        assert_eq!(std::fs::read(kept.path()).unwrap(), copied);
    }

    #[test]
    fn a_failed_write_is_reported() {
        // Every write to /dev/full fails as on a full disk.
        let file = OpenOptions::new().append(true).open("/dev/full").unwrap();
        let f = Folder::new();
        let reserve = f.0.join("reserve");
        std::fs::write(&reserve, "x").unwrap();
        let mut j = Journal { file, path: "/dev/full".into(), length: 0, broken: false, reserve: reserve.clone(), notice: None, failing: false };
        assert!(j.append(&events(1)).is_err());
        assert!(!reserve.exists(), "the reserve was given up");
        assert_eq!(j.length, 0);
        assert!(j.append(&events(1)).is_err());
    }
}
