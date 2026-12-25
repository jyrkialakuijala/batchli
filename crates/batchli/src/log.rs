//! The logs of the service's own actions, and why it did them. They are for agents that find out why something did not
//! work, with `batchli logs` or with grep.
//!
//! Each run has a file `log` in its folder, beside the output of its items, with everything about that run. The file `log`
//! of the whole service has what is not routine. Each line stands on its own: UTC time, level, action, then `key=value`,
//! with tabs between them. The logs are limited in size, and losing them does no harm.

use batchli_core::message::Message;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

/// When the file reaches this size it replaces the previous `log.1`, so there are at most two.
const SIZE: u64 = 16 << 20;
/// The same trouble is told again only after this many seconds.
const REPEAT: f64 = 600.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Critical,
    Error,
    Warning,
    Info,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Level::Critical => "critical",
            Level::Error => "error",
            Level::Warning => "warning",
            Level::Info => "info",
        }
    }

    /// As in syslog. The system journal writes `critical` to disk at once, so that it survives a crash.
    fn number(self) -> u8 {
        match self {
            Level::Critical => 2,
            Level::Error => 3,
            Level::Warning => 4,
            Level::Info => 6,
        }
    }
}

/// Write to stderr. The system journal takes the level from the prefix; a person at a terminal does not need it.
pub fn tell(level: Level, text: &str) {
    let text = text.replace('\n', " ");
    if std::env::var_os("JOURNAL_STREAM").is_some() {
        eprintln!("<{}>batchlid: {text}", level.number());
    } else {
        eprintln!("batchlid: {text}");
    }
}

/// UTC in the form 2026-12-24T22:31:15.123Z.
pub fn utc(time: f64) -> String {
    let milliseconds = (time.max(0.0) * 1000.0).round() as u64;
    let (seconds, rest) = (milliseconds / 1000, milliseconds % 1000);
    let (day, second) = ((seconds / 86400) as i64, seconds % 86400);
    // Days since 1970 to a date, in eras of 400 years that begin on 1 March.
    let z = day + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{rest:03}Z", second / 3600, second / 60 % 60, second % 60)
}

pub struct Log {
    path: PathBuf,
    file: Option<File>,
    length: u64,
    size: u64,
    told: HashMap<String, f64>,
}

impl Log {
    pub fn open(root: &Path) -> Log {
        Log::named(root, "log")
    }

    pub fn named(root: &Path, name: &str) -> Log {
        let mut log = Log { path: root.join(name), file: None, length: 0, size: SIZE, told: HashMap::new() };
        log.reopen();
        log
    }

    fn reopen(&mut self) {
        self.file = OpenOptions::new().create(true).append(true).open(&self.path).ok();
        self.length = self.file.as_ref().and_then(|f| f.metadata().ok()).map_or(0, |m| m.len());
    }

    /// Add a line. Warnings and worse also go to the system journal. A failure here must never stop the service.
    pub fn add(&mut self, level: Level, action: &Message, now: f64) {
        let text = action.encode_line();
        if level < Level::Info {
            tell(level, &text.replace('\t', " "));
        }
        if self.length >= self.size {
            let _ = std::fs::rename(&self.path, self.path.with_extension("1"));
            self.file = None;
        }
        if self.file.is_none() {
            self.reopen();
        }
        let line = format!("{}\t{}\t{text}\n", utc(now), level.name());
        match self.file.as_mut().map(|f| f.write_all(line.as_bytes())) {
            Some(Ok(())) => self.length += line.len() as u64,
            // It is opened again next time.
            _ => self.file = None,
        }
    }

    /// Add a line about a run to the file in its folder.
    pub fn add_to_run(&self, folder: &Path, level: Level, action: &Message, now: f64) {
        let path = folder.join("log");
        if std::fs::metadata(&path).is_ok_and(|m| m.len() >= self.size) {
            let _ = std::fs::rename(&path, path.with_extension("1"));
        }
        let line = format!("{}\t{}\t{}\n", utc(now), level.name(), action.encode_line());
        let _ = std::fs::create_dir_all(folder);
        let _ = OpenOptions::new().create(true).append(true).open(&path).and_then(|mut f| f.write_all(line.as_bytes()));
    }

    /// The latest lines about a run, oldest first, and how many older ones were left out. With an item: what happened to
    /// it, and requests about the whole run. Without: everything but the routine starts and ends.
    pub fn history(folder: &Path, item: Option<&str>, most: usize) -> (Vec<String>, usize) {
        let mut found = Vec::new();
        for path in [folder.join("log.1"), folder.join("log")] {
            let bytes = std::fs::read(path).unwrap_or_default();
            for line in String::from_utf8_lossy(&bytes).lines() {
                let mut parts = line.splitn(3, '\t');
                let (Some(time), Some(_), Some(rest)) = (parts.next(), parts.next(), parts.next()) else { continue };
                let Ok(m) = Message::decode_line(rest) else { continue };
                let wanted = match (item, m.get("item")) {
                    (Some(wanted), Some(got)) => wanted == got,
                    _ => !["start", "end"].contains(&m.verb.as_str()),
                };
                if !wanted {
                    continue;
                }
                let mut text = format!("{} {}", time.split('.').next().unwrap_or(time), m.verb);
                // What the reader has just asked for is not repeated.
                let known = |k: &str| ["run", "name", "project"].contains(&k) || (k == "item" && item.is_some());
                for (k, v) in m.fields.iter().filter(|(k, _)| !known(k)) {
                    text += &format!(" {k}={v}");
                }
                found.push(text);
            }
        }
        let omitted = found.len().saturating_sub(most);
        (found.split_off(omitted), omitted)
    }

    /// Something that does not work. It may be noticed several times a second, but is written once in a while.
    pub fn trouble(&mut self, level: Level, problem: &str, now: f64) {
        if self.told.get(problem).is_some_and(|&t| now - t < REPEAT && now >= t) {
            return;
        }
        if self.told.len() >= 1000 {
            self.told.clear();
        }
        self.told.insert(problem.to_string(), now);
        self.add(level, &Message::new("trouble").with("problem", problem), now);
    }
}

/// The time in seconds of what `utc` wrote.
fn seconds(utc: &str) -> Option<f64> {
    let (date, time) = utc.strip_suffix('Z')?.split_once('T')?;
    let whole = |text: &str| text.parse::<i64>().ok();
    let mut date = date.split('-').map(whole);
    let (y, m, d) = (date.next()??, date.next()??, date.next()??);
    let mut time = time.split(':').map(|t| t.parse::<f64>().ok());
    let (hour, minute, second) = (time.next()??, time.next()??, time.next()??);
    // The inverse of the above: years begin on 1 March.
    let (y, m) = if m > 2 { (y, m - 3) } else { (y - 1, m + 9) };
    let (era, yoe) = (y.div_euclid(400), y.rem_euclid(400));
    let day = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + (153 * m + 2) / 5 + d - 1 - 719_468;
    Some(day as f64 * 86400.0 + hour * 3600.0 + minute * 60.0 + second)
}

/// All lines of a log with their times, oldest first. Lines that make no sense are left out.
pub fn read(root: &Path, name: &str) -> Vec<(f64, Message)> {
    let mut all = Vec::new();
    for path in [root.join(name).with_extension("1"), root.join(name)] {
        let bytes = std::fs::read(path).unwrap_or_default();
        for line in String::from_utf8_lossy(&bytes).lines() {
            let mut parts = line.splitn(3, '\t');
            let (Some(time), Some(_), Some(rest)) = (parts.next(), parts.next(), parts.next()) else { continue };
            if let (Some(time), Ok(m)) = (seconds(time), Message::decode_line(rest)) {
                all.push((time, m));
            }
        }
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::testing::Folder;

    fn lines(f: &Folder, name: &str) -> Vec<String> {
        std::fs::read_to_string(f.0.join(name)).unwrap_or_default().lines().map(String::from).collect()
    }

    #[test]
    fn times() {
        for (t, text) in [
            (0.0, "1970-01-01T00:00:00.000Z"),
            (951_782_400.0, "2000-02-29T00:00:00.000Z"),
            (1_798_675_199.9996, "2026-12-31T00:00:00.000Z"),
            (4_102_444_799.5, "2099-12-31T23:59:59.500Z"),
        ] {
            assert_eq!(utc(t), text);
            assert!((seconds(text).unwrap() - t).abs() < 1e-3, "{text}");
        }
    }

    #[test]
    fn a_line_has_time_level_action_and_values() {
        let f = Folder::new();
        Log::open(&f.0).add(Level::Info, &Message::new("started").with("item", "a\tb\nc"), 0.0);
        Log::open(&f.0).add(Level::Error, &Message::new("x"), 1.0);
        let got = lines(&f, "log");
        assert_eq!(got, ["1970-01-01T00:00:00.000Z\tinfo\tstarted\titem=a\\tb\\nc", "1970-01-01T00:00:01.000Z\terror\tx"]);
    }

    #[test]
    fn what_was_written_is_read_and_nonsense_is_left_out() {
        let f = Folder::new();
        let mut log = Log::named(&f.0, "x");
        let m = Message::new("a").with("b", "c\td");
        log.add(Level::Info, &m, 1.5);
        std::fs::rename(f.0.join("x"), f.0.join("x.1")).unwrap();
        Log::named(&f.0, "x").add(Level::Info, &m, 951_782_400.25);
        let _ = OpenOptions::new().append(true).open(f.0.join("x")).unwrap().write_all(b"cut\n2026-13\tinfo\ta\n\xff\n2026-01-01T00");
        assert_eq!(read(&f.0, "x"), [(1.5, m.clone()), (951_782_400.25, m)]);
        assert_eq!(read(&f.0, "none"), []);
    }

    #[test]
    fn the_size_is_limited() {
        let f = Folder::new();
        let mut log = Log::open(&f.0);
        log.size = 1000;
        for i in 0..500 {
            log.add(Level::Info, &Message::new("started").with("i", i), 0.0);
        }
        let size = |n: &str| std::fs::metadata(f.0.join(n)).unwrap().len();
        assert!(size("log") <= 1100 && size("log.1") <= 1100);
        assert_eq!(std::fs::read_dir(&f.0).unwrap().count(), 2);
        assert!(lines(&f, "log").last().unwrap().ends_with("i=499"), "the newest line is there");
    }

    #[test]
    fn history_is_only_about_the_question() {
        let f = Folder::new();
        let log = Log::open(&f.0);
        let folder = f.0.join("run");
        for (t, (action, item)) in
            [("request", ""), ("start", "a"), ("start", "b"), ("end", "a"), ("did_not_start", "b")].into_iter().enumerate()
        {
            let mut m = Message::new(action).with("run", 1).with("name", "x");
            m.push_some("item", (!item.is_empty()).then_some(item));
            log.add_to_run(&folder, Level::Info, &m.with("n", t), t as f64);
        }
        let n = |item, most| {
            let (lines, omitted) = Log::history(&folder, item, most);
            (lines.iter().map(|l| l.rsplit('=').next().unwrap().to_string()).collect::<Vec<_>>().join(""), omitted)
        };
        assert_eq!(n(Some("a"), 9), ("013".into(), 0));
        assert_eq!(n(None, 9), ("04".into(), 0));
        assert_eq!(n(Some("a"), 2), ("13".into(), 1));
        assert_eq!(Log::history(&folder, Some("a"), 9).0[1], "1970-01-01T00:00:01 start n=1");
        assert_eq!(Log::history(&f.0.join("none"), None, 9), (vec![], 0));
        // Also after the file was exchanged.
        std::fs::rename(folder.join("log"), folder.join("log.1")).unwrap();
        assert_eq!(n(Some("a"), 9), ("013".into(), 0));
    }

    #[test]
    fn trouble_is_told_once_in_a_while() {
        let f = Folder::new();
        let mut log = Log::open(&f.0);
        for i in 0..5000 {
            log.trouble(Level::Error, "one", f64::from(i) * 0.25);
            // Alternating troubles do not hide each other's repetition.
            log.trouble(Level::Error, "two", f64::from(i) * 0.25);
        }
        assert_eq!(lines(&f, "log").len(), 6, "at 0, 600 and 1200 s for both");
    }

    #[test]
    fn a_log_that_cannot_be_written_does_no_harm() {
        let mut log = Log::open(Path::new("/no/such/folder"));
        log.add(Level::Info, &Message::new("x"), 0.0);
        let mut full = Log { path: "/dev/full".into(), file: None, length: 0, size: SIZE, told: HashMap::new() };
        full.add(Level::Info, &Message::new("x"), 0.0);
        full.add(Level::Info, &Message::new("x"), 0.0);
    }
}
