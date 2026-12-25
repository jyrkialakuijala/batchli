//! `batchlid job FOLDER`: the first process of every job. It starts the program and records how it ended, so that the
//! service can be restarted at any time without losing an outcome.

use crate::files::at;
use crate::log::{tell, Level};
use crate::secrets;
use crate::wake;
use batchli_core::message::Message;
use std::fs::{File, OpenOptions};
use std::io::{Seek, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// What to run. Written by the service into the folder of the attempt.
#[derive(Clone, Debug, PartialEq)]
pub struct Order {
    pub directory: PathBuf,
    pub command: Vec<String>,
    pub environment: Vec<(String, String)>,
    /// The file with the values of `--env`, which are not written here.
    pub secrets: Option<PathBuf>,
    /// Where to tell that the job has ended.
    pub wake: Option<PathBuf>,
}

impl Order {
    pub fn encode(&self) -> String {
        let mut m = Message::new("order").with("directory", self.directory.display());
        self.command.iter().for_each(|c| m.push("arg", c));
        self.environment.iter().for_each(|(k, v)| m.push("env", format!("{k}={v}")));
        m.push_some("secrets", self.secrets.as_ref().map(|p| p.display()));
        m.push_some("wake", self.wake.as_ref().map(|p| p.display()));
        m.encode()
    }

    pub fn decode(text: &str) -> Result<Order, String> {
        let m = Message::decode(text)?;
        Ok(Order {
            directory: m.need("directory")?.into(),
            command: m.all("arg").map(str::to_string).collect(),
            environment: m.all("env").filter_map(|e| e.split_once('=')).map(|(k, v)| (k.into(), v.into())).collect(),
            secrets: m.get("secrets").map(PathBuf::from),
            wake: m.get("wake").map(PathBuf::from),
        })
    }
}

/// How the program ended.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Record {
    pub exit: Option<i32>,
    pub signal: Option<i32>,
    pub cpu: f64,
    /// The largest resident size of any single process.
    pub peak: u64,
}

impl Record {
    pub fn encode(&self) -> String {
        let mut m = Message::new("ended").with("cpu", self.cpu).with("peak", self.peak);
        m.push_some("exit", self.exit);
        m.push_some("signal", self.signal);
        m.encode()
    }

    /// `None` while the program runs, or when it was ended together with its first process.
    pub fn read(folder: &Path) -> Option<Record> {
        let m = Message::decode(&std::fs::read_to_string(folder.join("exit")).ok()?).ok()?;
        let record = Record {
            exit: m.parse("exit").ok()?,
            signal: m.parse("signal").ok()?,
            cpu: m.number("cpu").ok()?,
            peak: m.number("peak").ok()?,
        };
        (record.exit.is_some() || record.signal.is_some()).then_some(record)
    }
}

/// The place for the record, with its disk space taken before the program starts. A program that fills the disk must not
/// lose its own outcome.
///
/// The record is not forced to disk: the output is not either, and a record that survives a power failure without the
/// output would be wrong. A record that is lost with the power means that the item runs again.
struct Place {
    file: File,
    temporary: PathBuf,
    folder: PathBuf,
}

impl Place {
    fn new(folder: &Path) -> std::io::Result<Place> {
        let temporary = folder.join(".exit");
        let mut file = File::create(&temporary)?;
        file.write_all(&[b' '; 4096])?;
        Ok(Place { file, temporary, folder: folder.to_path_buf() })
    }

    fn write(mut self, record: &Record) -> Result<(), String> {
        let text = record.encode();
        let written = (|| {
            self.file.rewind()?;
            self.file.write_all(text.as_bytes())?;
            self.file.set_len(text.len() as u64)?;
            std::fs::rename(&self.temporary, self.folder.join("exit"))
        })();
        at(&self.temporary, written)
    }
}

extern "C" fn ignore(_: libc::c_int) {}

fn used_by_children() -> (f64, u64) {
    // SAFETY: `usage` is valid memory for one rusage record, for which all zeros is a valid value.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage);
        usage
    };
    let seconds = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 * 1e-6;
    (seconds(usage.ru_utime) + seconds(usage.ru_stime), usage.ru_maxrss as u64 * 1024)
}

pub fn run(folder: &Path) -> Result<(), String> {
    let order = folder.join("order");
    let order = Order::decode(&at(&order, std::fs::read_to_string(&order))?)?;
    let open = |name: &str| {
        let path = folder.join(name);
        at(&path, OpenOptions::new().create(true).append(true).open(&path))
    };
    let (stdout, stderr) = (open("stdout")?, open("stderr")?);
    let place = at(folder, Place::new(folder))?;
    let private = order.secrets.as_deref().map(secrets::read).transpose()?.unwrap_or_default();
    let mut command = Command::new(order.command.first().ok_or("no command")?);
    command.args(&order.command[1..]).current_dir(&order.directory).env_clear();
    command.envs(private).envs(order.environment);
    command.stdin(Stdio::null()).stdout(stdout).stderr(stderr);
    // When the job is stopped, every process gets SIGTERM. This one must outlive the program to record its end. A handler,
    // unlike an ignored signal, is not inherited by the program.
    // SAFETY: the handler does nothing, so it is safe at any moment.
    unsafe {
        libc::signal(libc::SIGTERM, ignore as extern "C" fn(libc::c_int) as libc::sighandler_t);
    }
    let record = match command.spawn() {
        Ok(mut child) => {
            let status = child.wait().map_err(|e| e.to_string())?;
            let (cpu, peak) = used_by_children();
            Record { exit: status.code(), signal: status.signal(), cpu, peak }
        }
        Err(e) => {
            let _ = writeln!(open("stderr")?, "batchli: cannot start {:?}: {e}", order.command[0]);
            // As a shell does.
            Record { exit: Some(127), ..Record::default() }
        }
    };
    let written = place.write(&record);
    if let Some(path) = order.wake {
        wake::wake(&path);
    }
    written
}

pub fn main(folder: &Path) -> i32 {
    match run(folder) {
        Ok(()) => 0,
        Err(e) => {
            // The routine lines of jobs are not kept in the system journal, but errors are.
            tell(Level::Error, &format!("job {}: {e}", folder.display()));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::testing::Folder;

    fn order(folder: &Folder, command: &[&str]) {
        let order = Order {
            directory: folder.0.clone(),
            command: command.iter().map(|c| c.to_string()).collect(),
            environment: vec![("PATH".into(), "/usr/bin:/bin".into()), ("X".into(), "a=b\nc".into())],
            secrets: None,
            wake: None,
        };
        assert_eq!(Order::decode(&order.encode()).unwrap(), order);
        std::fs::write(folder.0.join("order"), order.encode()).unwrap();
        run(&folder.0).unwrap();
    }
    fn text(folder: &Folder, name: &str) -> String {
        std::fs::read_to_string(folder.0.join(name)).unwrap()
    }

    #[test]
    fn the_outcome_and_the_output_are_recorded() {
        let f = Folder::new();
        assert_eq!(Record::read(&f.0), None);
        order(&f, &["bash", "-c", "echo out; echo err >&2; exit 7"]);
        let record = Record::read(&f.0).unwrap();
        assert_eq!((record.exit, record.signal), (Some(7), None));
        assert!(record.peak > 0);
        assert_eq!((text(&f, "stdout"), text(&f, "stderr")), ("out\n".into(), "err\n".into()));
    }

    #[test]
    fn a_signal_is_recorded() {
        let f = Folder::new();
        order(&f, &["bash", "-c", "kill -9 $$"]);
        assert_eq!(Record::read(&f.0).unwrap().signal, Some(9));
    }

    #[test]
    fn a_program_that_cannot_start_says_why() {
        let f = Folder::new();
        order(&f, &["/no/such/program"]);
        assert_eq!(Record::read(&f.0).unwrap().exit, Some(127));
        assert!(text(&f, "stderr").contains("/no/such/program"));
    }

    #[test]
    fn only_the_given_environment_is_passed() {
        let f = Folder::new();
        order(&f, &["bash", "-c", "echo \"$X\" $HOME $CARGO_MANIFEST_DIR; pwd"]);
        assert_eq!(text(&f, "stdout"), format!("a=b\nc\n{}\n", f.0.canonicalize().unwrap().display()));
    }

    #[test]
    fn secrets_come_from_their_own_file() {
        let f = Folder::new();
        secrets::write(&f.0, 1, &[("KEY".into(), "s=1".into()), ("X".into(), "not this".into())]).unwrap();
        let order = Order {
            directory: f.0.clone(),
            command: ["sh", "-c", "echo $KEY $X"].map(String::from).to_vec(),
            environment: vec![("PATH".into(), "/usr/bin:/bin".into()), ("X".into(), "own".into())],
            secrets: Some(secrets::path(&f.0, 1)),
            wake: None,
        };
        assert_eq!(Order::decode(&order.encode()).unwrap(), order);
        std::fs::write(f.0.join("order"), order.encode()).unwrap();
        run(&f.0).unwrap();
        assert_eq!(text(&f, "stdout"), "s=1 own\n");
        assert!(!text(&f, "order").contains("s=1"));
    }

    #[test]
    fn the_place_of_the_record_is_taken_before_the_start() {
        let f = Folder::new();
        order(&f, &["sh", "-c", "stat -c %s .exit; test ! -e exit"]);
        assert_eq!(text(&f, "stdout"), "4096\n");
        assert_eq!(Record::read(&f.0).unwrap().exit, Some(0));
        assert!(!f.0.join(".exit").exists() && text(&f, "exit").len() < 200);
    }

    #[test]
    fn the_program_still_reacts_to_sigterm() {
        let f = Folder::new();
        order(&f, &["bash", "-c", "kill -TERM $$; sleep 5"]);
        assert_eq!(Record::read(&f.0).unwrap().signal, Some(15));
    }

    #[test]
    fn the_service_is_woken_after_the_record_is_there() {
        let f = Folder::new();
        let socket = wake::open(&f.0).unwrap();
        socket.set_nonblocking(true).unwrap();
        let order = Order {
            directory: f.0.clone(),
            command: vec!["/bin/true".into()],
            environment: vec![],
            secrets: None,
            wake: Some(wake::path(&f.0)),
        };
        assert_eq!(Order::decode(&order.encode()).unwrap(), order);
        std::fs::write(f.0.join("order"), order.encode()).unwrap();
        assert!(socket.recv(&mut [0; 8]).is_err());
        run(&f.0).unwrap();
        socket.recv(&mut [0; 8]).unwrap();
        assert_eq!(Record::read(&f.0).unwrap().exit, Some(0));
    }

    #[test]
    fn a_damaged_record_counts_as_none() {
        let f = Folder::new();
        for text in ["", "ended\n\n", "ended\ncpu=1\npeak=1\n\n", "ended\nexit=x\ncpu=1\npeak=1\n\n"] {
            std::fs::write(f.0.join("exit"), text).unwrap();
            assert_eq!(Record::read(&f.0), None, "{text:?}");
        }
    }
}
