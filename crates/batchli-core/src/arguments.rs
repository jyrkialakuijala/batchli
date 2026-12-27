//! The command line. Anything unknown is refused, never ignored, and the refusal names the right form.

use crate::items::{check_name, parse_separator, Source, Template};
use crate::report::check_pair;
use crate::units::{parse_bytes, parse_seconds};

#[derive(Clone, Debug, PartialEq)]
pub struct Refusal {
    pub problem: String,
    pub hint: String,
}

fn refuse<T>(problem: impl Into<String>, hint: impl Into<String>) -> Result<T, Refusal> {
    Err(Refusal { problem: problem.into(), hint: hint.into() })
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Limits {
    pub timeout: Option<f64>,
    pub jobs: Option<u32>,
    pub memory: Option<u64>,
    pub cpus: u32,
    pub gpus: u32,
    pub exclusive: bool,
    pub retries: Option<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    pub name: Option<String>,
    pub template: Template,
    pub sources: Vec<Source>,
    pub separator: Option<String>,
    pub limits: Limits,
    pub send: Vec<String>,
    pub after: Vec<String>,
    /// `NAME` or `NAME=VALUE`, for variables outside the usual ones.
    pub environment: Vec<String>,
    pub dry_run: bool,
    pub detach: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Run(Box<Run>),
    Wait { name: String, count: Option<u64>, timeout: Option<f64> },
    Results { name: String },
    Status,
    Logs { name: String, item: Option<String> },
    Stop { name: String, reason: Option<String>, force: bool },
    Kill { name: String, reason: Option<String>, force: bool },
    Resume { name: String, force: bool },
    /// For people: next in line, or with `undo` back to the usual place.
    Promote { name: String, undo: bool },
    Retry { name: String, force: bool, environment: Vec<String> },
    Update { name: String, program: String, force: bool },
    Rerun { name: String, program: Option<String>, environment: Vec<String> },
    Delete { name: String, old: bool, force: bool },
    Report { pairs: Vec<(String, String)> },
    /// For the authors of Batchli, so not in the help for agents.
    Statistics { days: f64 },
    Help,
    Version,
}

const VERBS: &str = "run, wait, results, status, logs, stop, resume, kill, retry, update, rerun, delete, report";

/// Check the value of `--env`: NAME or NAME=VALUE.
fn variable(v: &str) -> Result<String, Refusal> {
    let name = v.split('=').next().unwrap_or("");
    let good = !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if !good || name.starts_with("BATCHLI_") {
        return refuse(format!("--env {name} does not name a variable"), "Write --env NAME or --env NAME=VALUE");
    }
    Ok(v.to_string())
}

/// An option: its names, and whether it takes a value.
type Known = (&'static [&'static str], bool);

const RUN: &[Known] = &[
    (&["--name"], true),
    (&["-a", "--arg-file"], true),
    (&["--colsep", "-C"], true),
    (&["--timeout"], true),
    (&["-j", "--jobs"], true),
    (&["--mem"], true),
    (&["--cpus"], true),
    (&["--gpus"], true),
    (&["--retries"], true),
    (&["--send"], true),
    (&["--after"], true),
    (&["--env"], true),
    (&["--exclusive"], false),
    (&["--dry-run"], false),
    (&["--detach", "-d"], false),
];
const END: &[Known] = &[(&["--reason"], true), (&["--force"], false)];

/// Reads options until the first word that is not one.
struct Options<'a> {
    verb: &'a str,
    known: &'static [Known],
    words: &'a [String],
    /// Stop at the first word that is not an option.
    leading_only: bool,
    plain: Vec<String>,
}

impl Options<'_> {
    fn next(&mut self) -> Result<Option<(&'static str, String)>, Refusal> {
        while let Some((word, rest)) = self.words.split_first() {
            if word == "--" {
                self.words = rest;
                self.plain.extend(std::mem::take(&mut self.words).iter().cloned());
                return Ok(None);
            }
            if !word.starts_with('-') || word == "-" {
                if self.leading_only {
                    self.plain.extend(std::mem::take(&mut self.words).iter().cloned());
                    return Ok(None);
                }
                self.plain.push(word.clone());
                self.words = rest;
                continue;
            }
            self.words = rest;
            let (option, mut value) = match word.split_once('=') {
                Some((o, v)) if word.starts_with("--") => (o.to_string(), Some(v.to_string())),
                _ => (word.clone(), None),
            };
            let mut found = self.known.iter().find(|(names, _)| names.contains(&option.as_str()));
            if found.is_none() && !word.starts_with("--") && word.is_char_boundary(2) && word.len() > 2 {
                // A value joined to a short option, such as -j4.
                found = self.known.iter().find(|(names, takes)| *takes && names.contains(&&word[..2]));
                value = Some(word[2..].to_string());
            }
            let Some((names, takes_value)) = found else {
                return Err(unknown_option(self.verb, &option));
            };
            if !takes_value {
                if value.is_some() {
                    return refuse(format!("{option} takes no value"), format!("Write {option} alone"));
                }
                return Ok(Some((names[0], String::new())));
            }
            let value = match value {
                Some(v) => v,
                None => {
                    let Some((v, rest)) = self.words.split_first() else {
                        return refuse(format!("{option} needs a value"), format!("Write {option} VALUE"));
                    };
                    self.words = rest;
                    v.clone()
                }
            };
            return Ok(Some((names[0], value)));
        }
        Ok(None)
    }
}

fn unknown_option(verb: &str, option: &str) -> Refusal {
    let hint = match option {
        "--memory" | "--ram" | "--mem-per-cpu" | "--memory-max" | "-m" | "--memfree" => "Use --mem 20G, or leave it out: memory is learned",
        "--time" | "-t" | "--time-limit" | "--limit-time" | "--walltime" | "--max-time" => {
            "Use --timeout 10m, for each item. A plain number is seconds"
        }
        "--gpu" => "Use --gpus 1",
        "--threads" | "--cores" | "--cpu" | "-c" | "--cpus-per-task" | "--ncpus" => "Use --cpus 8, the threads of one process",
        "--parallel" | "--limit" | "--max-parallel" | "--concurrency" | "-P" | "--max-procs" | "--workers" => {
            "Use -j 4, or leave it out: Batchli chooses the number"
        }
        "--file" | "--input" | "--items" | "--input-file" | "--args-file" | "-i" => {
            "Use -a FILE for a list of items, or --send FILE for a file that the program reads"
        }
        "--extra-file" | "--with-file" | "--transferfile" => "Use --send FILE",
        "--restartable" | "--requeue" | "--restart" | "--retry" => "Use --retries 3",
        "--experiment" | "--job-name" | "-J" | "--id" | "-n" => "Use --name NAME",
        "--delimiter" | "--delim" | "--sep" | "--columns" | "--tab" => "Use --colsep '\\t', then {1} and {2}",
        "--dependency" | "--depends-on" | "--needs" => "Use --after NAME",
        "--preview" | "--dryrun" => "Use --dry-run",
        "--done" | "--min" | "--items-done" | "--at-least" => "Use --count 50",
        "--binary" | "--exe" | "--command" => "Use --program ./prog",
        "--name" if verb == "rerun" => "Leave --name out: versions of one name are compared with each other",
        "-f" => "Use --force, if the work is really yours",
        _ => {
            return Refusal {
                problem: format!("batchli {verb} has no option {option}"),
                hint: format!("Options of the program go after its name. See: batchli help. Known here: {}", known_options(verb)),
            }
        }
    };
    Refusal { problem: format!("batchli {verb} has no option {option}"), hint: hint.into() }
}

fn known_options(verb: &str) -> String {
    let known: &[Known] = match verb {
        "run" => RUN,
        "stop" | "kill" => END,
        "wait" => &[(&["--count"], true), (&["--timeout"], true)],
        "update" => &[(&["--program"], true), (&["--force"], false)],
        "rerun" => &[(&["--program"], true)],
        "retry" => &[(&["--failed"], false), (&["--force"], false)],
        "resume" => &[(&["--force"], false)],
        "delete" => &[(&["--old"], false), (&["--force"], false)],
        "statistics" => &[(&["--days"], true)],
        "promote" => &[(&["--undo"], false)],
        _ => &[],
    };
    if known.is_empty() {
        return "none".into();
    }
    known.iter().map(|(names, _)| names[0]).collect::<Vec<_>>().join(" ")
}

pub fn parse(words: &[String]) -> Result<Command, Refusal> {
    let Some((verb, rest)) = words.split_first() else {
        return Ok(Command::Help);
    };
    match verb.as_str() {
        "run" => parse_run(rest),
        "help" | "--help" | "-h" => Ok(Command::Help),
        "--version" | "-V" | "version" => Ok(Command::Version),
        _ if rest.iter().take_while(|w| *w != "--").any(|w| w == "--help" || w == "-h") => Ok(Command::Help),
        "wait" => {
            let (mut count, mut timeout) = (None, None);
            let name = one_name("wait", rest, &[(&["--count"], true), (&["--timeout"], true)], |o, v| {
                match o {
                    "--count" => count = Some(whole(o, v, 1)?),
                    _ => timeout = Some(time(o, v)?),
                }
                Ok(())
            })?;
            Ok(Command::Wait { name, count, timeout })
        }
        "results" => Ok(Command::Results { name: one_name("results", rest, &[], |_, _| Ok(()))? }),
        "status" => {
            // Many agents expect `status NAME`. The state of one run is a part of its results.
            if rest.is_empty() {
                Ok(Command::Status)
            } else {
                Ok(Command::Results { name: one_name("status", rest, &[], |_, _| Ok(()))? })
            }
        }
        "logs" => {
            let plain = plain_words("logs", rest, &[], |_, _| Ok(()))?;
            let Some((first, more)) = plain.split_first() else {
                return refuse("batchli logs needs a name", "Write: batchli logs NAME ITEM");
            };
            let (name, item) = match first.split_once('/') {
                Some((name, item)) if more.is_empty() => (name.to_string(), Some(item.to_string())),
                _ => (first.clone(), (!more.is_empty()).then(|| more.join(" "))),
            };
            good_name(&name)?;
            Ok(Command::Logs { name, item })
        }
        "stop" | "kill" => {
            let (mut reason, mut force) = (None, false);
            let name = one_name(verb, rest, END, |o, v| {
                match o {
                    "--reason" => reason = Some(v.to_string()),
                    _ => force = true,
                }
                Ok(())
            })?;
            Ok(if verb == "stop" { Command::Stop { name, reason, force } } else { Command::Kill { name, reason, force } })
        }
        "resume" => {
            let mut force = false;
            let name = one_name("resume", rest, &[(&["--force"], false)], |_, _| {
                force = true;
                Ok(())
            })?;
            Ok(Command::Resume { name, force })
        }
        "promote" => {
            let mut undo = false;
            let name = one_name("promote", rest, &[(&["--undo"], false)], |_, _| {
                undo = true;
                Ok(())
            })?;
            Ok(Command::Promote { name, undo })
        }
        "retry" => {
            let (mut force, mut environment) = (false, Vec::new());
            let known: &[Known] = &[(&["--failed"], false), (&["--force"], false), (&["--env"], true)];
            let name = one_name("retry", rest, known, |o, v| {
                match o {
                    "--force" => force = true,
                    "--env" => environment.push(variable(v)?),
                    _ => {}
                }
                Ok(())
            })?;
            Ok(Command::Retry { name, force, environment })
        }
        "update" => {
            let (mut program, mut force) = (None, false);
            let name = one_name("update", rest, &[(&["--program"], true), (&["--force"], false)], |o, v| {
                match o {
                    "--program" => program = Some(v.to_string()),
                    _ => force = true,
                }
                Ok(())
            })?;
            match program {
                Some(program) if !program.is_empty() => Ok(Command::Update { name, program, force }),
                _ => refuse("batchli update needs the new program", format!("Write: batchli update {name} --program ./prog")),
            }
        }
        "rerun" => {
            let (mut program, mut environment) = (None, Vec::new());
            let name = one_name("rerun", rest, &[(&["--program"], true), (&["--env"], true)], |o, v| {
                match o {
                    "--env" => environment.push(variable(v)?),
                    _ => program = Some(v.to_string()),
                }
                Ok(())
            })?;
            Ok(Command::Rerun { name, program, environment })
        }
        "delete" => {
            let (mut old, mut force) = (false, false);
            let name = one_name("delete", rest, &[(&["--old"], false), (&["--force"], false)], |o, _| {
                match o {
                    "--old" => old = true,
                    _ => force = true,
                }
                Ok(())
            })?;
            Ok(Command::Delete { name, old, force })
        }
        "statistics" => {
            let mut days = 7.0;
            let plain = plain_words("statistics", rest, &[(&["--days"], true)], |o, v| {
                days = v.parse().ok().filter(|d| *d > 0.0 && *d < 1e5).ok_or_else(|| Refusal {
                    problem: format!("{o} {v} is not a number of days"),
                    hint: "Write: batchli statistics --days 7".into(),
                })?;
                Ok(())
            })?;
            if plain.is_empty() { Ok(Command::Statistics { days }) } else { refuse("batchli statistics takes no name", "Write: batchli statistics --days 7") }
        }
        "report" => {
            if rest.is_empty() {
                return refuse("batchli report needs a result", "Write: batchli report score=0.91");
            }
            let pairs = rest.iter().map(|w| check_pair(w)).collect::<Result<_, _>>();
            pairs.map(|pairs| Command::Report { pairs }).or_else(|e| refuse(e, "Write: batchli report score=0.91 steps=500"))
        }
        _ => {
            let hint = match verb.as_str() {
                "map" | "submit" | "exec" | "start" | "queue" | "add" | "srun" | "sbatch" | "product" => {
                    "Use: batchli run --name NAME ./prog {} ::: a b c"
                }
                "ps" | "list" | "ls" | "jobs" | "queue-status" | "squeue" | "top" => "Use: batchli status",
                "continue" | "unpause" => "Use: batchli resume NAME",
                "rm" | "remove" | "clean" | "purge" | "prune" => "Use: batchli delete NAME, for the files of a run that has ended",
                "cancel" | "abort" | "pause" | "scancel" => {
                    "Use: batchli stop NAME (can be resumed) or batchli kill NAME (for good)"
                }
                "output" | "log" | "cat" | "show" => "Use: batchli logs NAME ITEM",
                "result" if rest.first().is_some_and(|w| w.starts_with("--") || w.contains('=')) => "Inside a job, write: batchli report score=0.91",
                "peek" | "result" | "partial" | "progress" => "Use: batchli results NAME",
                "ai" | "pi" | "ask" | "llm" | "model" => "Use the agent program itself: pi -p 'QUESTION' < /dev/null. Batchli limits its queries",
                "replace" | "swap" => "Use: batchli update NAME --program ./prog",
                "after" => "Use: batchli run --after NAME ./prog",
                _ => "",
            };
            let hint = if hint.is_empty() { format!("The commands are: {VERBS}. See: batchli help") } else { hint.into() };
            refuse(format!("batchli has no command {verb:?}"), hint)
        }
    }
}

fn plain_words(
    verb: &str,
    words: &[String],
    known: &'static [Known],
    mut take: impl FnMut(&'static str, &str) -> Result<(), Refusal>,
) -> Result<Vec<String>, Refusal> {
    let mut options = Options { verb, known, words, leading_only: false, plain: Vec::new() };
    while let Some((option, value)) = options.next()? {
        take(option, &value)?;
    }
    Ok(options.plain)
}

fn one_name(
    verb: &str,
    words: &[String],
    known: &'static [Known],
    take: impl FnMut(&'static str, &str) -> Result<(), Refusal>,
) -> Result<String, Refusal> {
    let plain = plain_words(verb, words, known, take)?;
    match plain.as_slice() {
        [name] => {
            good_name(name)?;
            Ok(name.clone())
        }
        [] => refuse(format!("batchli {verb} needs a name"), format!("Write: batchli {verb} NAME. See: batchli status")),
        [name, program, ..] if verb == "update" || verb == "rerun" => refuse(
            format!("batchli {verb} takes one name; its command stays the same"),
            format!("Write: batchli {verb} {name} --program {program}"),
        ),
        [_, more @ ..] => refuse(format!("batchli {verb} takes one name, but got also {more:?}"), "Give one name for each command"),
    }
}

fn good_name(name: &str) -> Result<(), Refusal> {
    check_name(name).or_else(|e| refuse(e, "See the names with: batchli status"))
}

fn whole(option: &str, value: &str, least: u64) -> Result<u64, Refusal> {
    match value.parse::<u64>() {
        Ok(n) if n >= least && n <= u64::from(u32::MAX) => Ok(n),
        _ => refuse(format!("{option} {value} is not a whole number of at least {least}"), format!("Write for example {option} 4")),
    }
}

fn time(option: &str, value: &str) -> Result<f64, Refusal> {
    match parse_seconds(value) {
        Ok(t) if t > 0.0 => Ok(t),
        Ok(_) => refuse(format!("{option} {value} is no time at all"), format!("Write for example {option} 10m")),
        Err(e) => refuse(e, format!("Write for example {option} 10m")),
    }
}

fn parse_run(words: &[String]) -> Result<Command, Refusal> {
    let mut run = Run {
        name: None,
        template: Template::Arguments(Vec::new()),
        sources: Vec::new(),
        separator: None,
        limits: Limits { cpus: 1, ..Limits::default() },
        send: Vec::new(),
        after: Vec::new(),
        environment: Vec::new(),
        dry_run: false,
        detach: false,
    };
    if words.first().is_some_and(|w| w == "--help" || w == "-h") {
        return Ok(Command::Help);
    }
    let mut options = Options { verb: "run", known: RUN, words, leading_only: true, plain: Vec::new() };
    while let Some((option, value)) = options.next()? {
        let v = value.as_str();
        match option {
            "--name" => {
                check_name(v).or_else(|e| refuse(e, "Write for example --name sweep7"))?;
                run.name = Some(value);
            }
            "-a" => run.sources.push(Source::File(value)),
            "--colsep" => run.separator = Some(parse_separator(v).or_else(|e| refuse(e, "Write --colsep '\\t'"))?),
            "--timeout" => run.limits.timeout = Some(time(option, v)?),
            // GNU parallel: -j 0 means as many as possible, which is what happens without -j.
            "-j" => run.limits.jobs = Some(whole(option, v, 0)? as u32).filter(|&n| n > 0),
            "--mem" => {
                let bytes = parse_bytes(v).or_else(|e| refuse(e, "Write --mem 20G, or leave it out: memory is learned"))?;
                if bytes < 1 << 20 {
                    return refuse(format!("--mem {v} is only {bytes} bytes"), "Write a unit, for example --mem 500M or --mem 20G");
                }
                run.limits.memory = Some(bytes);
            }
            "--cpus" => run.limits.cpus = whole(option, v, 1)? as u32,
            "--gpus" => run.limits.gpus = whole(option, v, 0)? as u32,
            "--retries" => run.limits.retries = Some(whole(option, v, 0)? as u32),
            "--send" => run.send.push(value),
            "--after" => {
                good_name(v)?;
                run.after.push(value);
            }
            "--env" => run.environment.push(variable(v)?),
            "--exclusive" => run.limits.exclusive = true,
            "--dry-run" => run.dry_run = true,
            _ => run.detach = true,
        }
    }
    let mut command = Vec::new();
    let mut rest = options.plain.as_slice();
    while let Some((word, after)) = rest.split_first() {
        if word.starts_with(":::") {
            break;
        }
        command.push(word.clone());
        rest = after;
    }
    while let Some((marker, after)) = rest.split_first() {
        let end = after.iter().position(|w| w.starts_with(":::")).unwrap_or(after.len());
        let (values, more) = after.split_at(end);
        match marker.as_str() {
            ":::" if values.is_empty() => return refuse("::: has no items after it", "Write ::: a b c, or :::: FILE for one item per line"),
            ":::" => run.sources.push(Source::Values(values.to_vec())),
            "::::" if values.is_empty() => return refuse(":::: has no file after it", "Write :::: FILE, with one item per line"),
            "::::" => run.sources.extend(values.iter().cloned().map(Source::File)),
            _ => return refuse(format!("{marker} is not supported"), "Use ::: a b c or :::: FILE. For pairs, use --colsep"),
        }
        rest = more;
    }
    if let Some(name) = command.first().filter(|w| w.as_str() == "batchli") {
        return refuse(format!("{name} cannot run itself"), "Submit the program directly");
    }
    let has_hole = Template::Arguments(command.clone())
        .fill(&crate::items::Item { columns: vec![String::new()], key: String::new() }, 1)
        .map_or(true, |filled| filled.len() == command.len());
    run.template = Template::new(command).or_else(|e| refuse(e, "Write: batchli run --name NAME ./prog {} ::: a b c"))?;
    if run.sources.is_empty() {
        if run.separator.is_some() {
            return refuse("--colsep needs a list of items", "Add ::: a b c, or :::: FILE");
        }
        if has_hole {
            return refuse("The command has a placeholder such as {}, but there are no items", "Add ::: a b c, or :::: FILE");
        }
    }
    Ok(Command::Run(Box::new(run)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &[&str]) -> Vec<String> {
        line.iter().map(|w| w.to_string()).collect()
    }
    fn ok(line: &[&str]) -> Command {
        parse(&words(line)).unwrap_or_else(|e| panic!("{line:?}: {e:?}"))
    }
    fn run(line: &[&str]) -> Run {
        match ok(line) {
            Command::Run(run) => *run,
            other => panic!("{other:?}"),
        }
    }
    fn hint(line: &[&str]) -> String {
        match parse(&words(line)) {
            Err(r) => {
                assert!(!r.hint.is_empty() && !r.problem.is_empty(), "{line:?}");
                r.hint
            }
            Ok(c) => panic!("{line:?} was accepted: {c:?}"),
        }
    }

    #[test]
    fn commands_for_people() {
        let read = |words: &str| parse(&words.split(' ').map(String::from).collect::<Vec<_>>());
        assert_eq!(read("promote x"), Ok(Command::Promote { name: "x".into(), undo: false }));
        assert_eq!(read("promote --undo x"), Ok(Command::Promote { name: "x".into(), undo: true }));
        assert_eq!(read("statistics"), Ok(Command::Statistics { days: 7.0 }));
        assert_eq!(read("statistics --days 0.5"), Ok(Command::Statistics { days: 0.5 }));
        for wrong in ["promote", "promote x y", "statistics x", "statistics --days 0", "statistics --days x", "statistics --days nan"] {
            assert!(read(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_run_like_gnu_parallel() {
        let r = run(&["run", "--name", "s7", "./generate", "--seed", "{}", ":::", "1", "2"]);
        assert_eq!(r.name.as_deref(), Some("s7"));
        assert_eq!(r.template.words(), ["./generate", "--seed", "{}"]);
        assert_eq!(r.sources, [Source::Values(words(&["1", "2"]))]);
        assert_eq!(r.limits, Limits { cpus: 1, ..Limits::default() });
    }

    #[test]
    fn a_double_dash_is_optional() {
        let with = run(&["run", "-a", "s.txt", "--", "./g", "{}"]);
        assert_eq!(with, run(&["run", "-a", "s.txt", "./g", "{}"]));
        assert_eq!(with.sources, [Source::File("s.txt".into())]);
        assert_eq!(run(&["run", "--", "./g", "{}", ":::", "1"]).sources.len(), 1);
    }

    #[test]
    fn item_files_after_the_command() {
        assert_eq!(run(&["run", "./g", "::::", "a", "b"]).sources, [Source::File("a".into()), Source::File("b".into())]);
        let r = run(&["run", "./g", "{1}", "{2}", ":::", "1", "2", "::::", "f"]);
        assert_eq!(r.sources, [Source::Values(words(&["1", "2"])), Source::File("f".into())]);
    }

    #[test]
    fn every_limit() {
        let r = run(&[
            "run", "--timeout", "10m", "-j", "4", "--mem", "20G", "--cpus", "8", "--gpus", "1", "--retries", "3", "--exclusive", "./g",
        ]);
        let want = Limits {
            timeout: Some(600.0),
            jobs: Some(4),
            memory: Some(20 << 30),
            cpus: 8,
            gpus: 1,
            exclusive: true,
            retries: Some(3),
        };
        assert_eq!(r.limits, want);
    }

    #[test]
    fn values_can_be_joined() {
        let r = run(&["run", "-j4", "--timeout=90", "--mem=1G", "./g"]);
        assert_eq!((r.limits.jobs, r.limits.timeout, r.limits.memory), (Some(4), Some(90.0), Some(1 << 30)));
        assert_eq!(run(&["run", "--jobs", "2", "./g"]).limits.jobs, Some(2));
        assert_eq!(run(&["run", "-j0", "./g"]).limits.jobs, None);
    }

    #[test]
    fn options_of_the_program_are_left_alone() {
        let r = run(&["run", "./g", "--timeout", "5", "-j", "x", "--unknown"]);
        assert_eq!(r.template.words().len(), 6);
        assert_eq!(r.limits.timeout, None);
    }

    #[test]
    fn lists_of_options() {
        let r = run(&["run", "--send", "a", "--send", "b", "--after", "x", "--after", "y", "--dry-run", "--detach", "./g"]);
        assert_eq!((r.send, r.after), (words(&["a", "b"]), words(&["x", "y"])));
        assert!(r.dry_run && r.detach);
    }

    #[test]
    fn variables() {
        assert_eq!(run(&["run", "--env", "A", "--env", "B=c=d", "./g"]).environment, words(&["A", "B=c=d"]));
        for bad in ["", "=x", "a b", "BATCHLI_JOB=1"] {
            hint(&["run", "--env", bad, "./g"]);
        }
    }

    #[test]
    fn columns() {
        let r = run(&["run", "--colsep", "\\t", "./c", "{1}", "{2}", "::::", "p.tsv"]);
        assert_eq!(r.separator.as_deref(), Some("\t"));
    }

    #[test]
    fn a_quoted_command_uses_a_shell() {
        assert!(run(&["run", "zcat {} | wc -l", "::::", "l"]).template.is_shell());
        assert!(hint(&["run", "zcat", "{}", "|", "wc", "::::", "l"]).contains("batchli run"));
    }

    #[test]
    fn placeholders_need_items() {
        for line in [&["run", "./g", "{}"][..], &["run", "./g", "{2}"], &["run", "zcat {} | wc"]] {
            assert!(hint(line).contains(":::"), "{line:?}");
        }
        assert!(hint(&["run", "--colsep", ",", "./g"]).contains(":::"));
        run(&["run", "./g", "{\"a\": 1}"]);
    }

    #[test]
    fn empty_or_unsupported_lists() {
        for line in [&["run", "./g", ":::"][..], &["run", "./g", "::::"], &["run", "./g", ":::", "a", ":::+", "b"]] {
            hint(line);
        }
        assert!(hint(&["run"]).contains("./prog"));
        assert!(hint(&["run", ":::", "a"]).contains("./prog"));
    }

    #[test]
    fn batchli_does_not_run_itself() {
        hint(&["run", "batchli", "run", "x"]);
    }

    /// Forms that agents guessed without documentation (bench/client-docs), and what the refusal must teach.
    #[test]
    fn wrong_guesses_are_taught() {
        for (line, teaches) in [
            (&["run", "--memory", "20G", "./g"][..], "--mem "),
            (&["run", "--time-limit", "10m", "./g"], "--timeout"),
            (&["run", "--time=60", "./g"], "--timeout"),
            (&["run", "--gpu", "1", "./g"], "--gpus 1"),
            (&["run", "--threads", "8", "./g"], "--cpus"),
            (&["run", "--limit", "4", "./g"], "-j 4"),
            (&["run", "--file", "m.bin", "./g"], "--send"),
            (&["run", "--input", "m.bin", "./g"], "--send"),
            (&["run", "--restartable", "./g"], "--retries"),
            (&["run", "--columns", "p.tsv", "./g"], "--colsep"),
            (&["map", "--file", "s.txt", "./g"], "batchli run"),
            (&["continue", "s7"], "resume"),
            (&["output", "s7", "17"], "logs"),
            (&["cancel", "--force", "s7"], "kill"),
            (&["rm", "s7"], "batchli delete"),
            (&["delete", "s7", "--all"], "--old"),
            (&["ps"], "status"),
            (&["list"], "status"),
            (&["peek", "s7"], "results"),
            (&["replace", "s7", "--program", "./g"], "update"),
            (&["wait", "s7", "--done", "50"], "--count"),
            (&["report", "--score", "0.9"], "score=0.91"),
            (&["result", "--score", "0.91"], "batchli report score=0.91"),
            (&["result", "score=0.91"], "batchli report score=0.91"),
            (&["result", "s7"], "batchli results"),
            (&["update", "s7", "--", "./g", "--seed"], "--program ./g"),
            (&["rerun", "s7", "--name", "s8", "--program", "./g"], "compared"),
            (&["after", "s7", "./e"], "--after"),
        ] {
            assert!(hint(line).contains(teaches), "{line:?}: {}", hint(line));
        }
    }

    #[test]
    fn unknown_words_list_what_exists() {
        assert!(hint(&["frobnicate"]).contains("rerun"));
        assert!(hint(&["run", "--frobnicate", "./g"]).contains("--timeout"));
        assert!(hint(&["results", "s", "--x"]).contains("none"));
    }

    #[test]
    fn bad_values() {
        for line in [
            &["run", "--mem", "20", "./g"][..],
            &["run", "--mem", "lots", "./g"],
            &["run", "--timeout", "0", "./g"],
            &["run", "--timeout", "0:10:00", "./g"],
            &["run", "--cpus", "0", "./g"],
            &["run", "--cpus", "-1", "./g"],
            &["run", "-j", "x", "./g"],
            &["run", "--name", "a/b", "./g"],
            &["run", "--exclusive=1", "./g"],
            &["run", "--timeout"],
            &["wait", "s", "--count", "0"],
            &["run", "--retries", "99999999999", "./g"],
            &["run", "-é", "./g"],
        ] {
            hint(line);
        }
    }

    #[test]
    fn wait() {
        assert_eq!(ok(&["wait", "s"]), Command::Wait { name: "s".into(), count: None, timeout: None });
        let want = Command::Wait { name: "s".into(), count: Some(50), timeout: Some(600.0) };
        assert_eq!(ok(&["wait", "s", "--count", "50", "--timeout", "10m"]), want);
        assert_eq!(ok(&["wait", "--timeout=10m", "--count=50", "s"]), want);
    }

    #[test]
    fn logs() {
        let one = Command::Logs { name: "s".into(), item: Some("17".into()) };
        assert_eq!(ok(&["logs", "s", "17"]), one);
        assert_eq!(ok(&["logs", "s/17"]), one);
        assert_eq!(ok(&["logs", "s"]), Command::Logs { name: "s".into(), item: None });
        assert_eq!(ok(&["logs", "s", "50", "a/b.png"]), Command::Logs { name: "s".into(), item: Some("50 a/b.png".into()) });
        hint(&["logs"]);
    }

    #[test]
    fn ending_and_continuing() {
        let stop = Command::Stop { name: "s".into(), reason: Some("worse".into()), force: true };
        assert_eq!(ok(&["stop", "s", "--reason", "worse", "--force"]), stop);
        assert_eq!(ok(&["kill", "s"]), Command::Kill { name: "s".into(), reason: None, force: false });
        assert_eq!(ok(&["delete", "s"]), Command::Delete { name: "s".into(), old: false, force: false });
        assert_eq!(ok(&["delete", "--old", "s", "--force"]), Command::Delete { name: "s".into(), old: true, force: true });
        assert_eq!(ok(&["resume", "s"]), Command::Resume { name: "s".into(), force: false });
        assert_eq!(ok(&["retry", "s", "--failed"]), Command::Retry { name: "s".into(), force: false, environment: vec![] });
        assert_eq!(ok(&["retry", "s", "--env", "K"]), Command::Retry { name: "s".into(), force: false, environment: words(&["K"]) });
    }

    #[test]
    fn versions() {
        let update = Command::Update { name: "s".into(), program: "./g".into(), force: false };
        assert_eq!(ok(&["update", "s", "--program", "./g"]), update);
        hint(&["update", "s"]);
        assert_eq!(ok(&["rerun", "s", "--program", "./g2"]), Command::Rerun { name: "s".into(), program: Some("./g2".into()), environment: vec![] });
        assert_eq!(ok(&["rerun", "s", "--env", "K=v"]), Command::Rerun { name: "s".into(), program: None, environment: words(&["K=v"]) });
    }

    #[test]
    fn reports() {
        let pairs = vec![("score".to_string(), "0.91".to_string()), ("steps".to_string(), "5".to_string())];
        assert_eq!(ok(&["report", "score=0.91", "steps=5"]), Command::Report { pairs });
        hint(&["report"]);
        hint(&["report", "Score=1"]);
    }

    #[test]
    fn names_are_required_once() {
        for verb in ["wait", "results", "stop", "kill", "resume", "retry", "rerun"] {
            assert!(hint(&[verb]).contains("NAME"));
            hint(&[verb, "a", "b"]);
            hint(&[verb, "../a"]);
        }
    }

    #[test]
    fn help_and_version() {
        for line in [&[][..], &["help"], &["--help"], &["help", "agent"], &["wait", "--help"], &["run", "--help"]] {
            assert_eq!(ok(line), Command::Help);
        }
        assert_eq!(ok(&["--version"]), Command::Version);
        assert_eq!(ok(&["status"]), Command::Status);
        assert_eq!(ok(&["status", "s7"]), Command::Results { name: "s7".into() });
        hint(&["status", "s7", "x"]);
        assert_eq!(run(&["run", "./g", "--help"]).template.words(), ["./g", "--help"]);
    }
}
