//! Agents overload one computer, with and without Batchli. See README.md beside this crate.
#![forbid(unsafe_code)]

mod replay;
mod workload;
mod world;

use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};
use workload::{Computer, GIB};
use world::{Outcome, Scenario, Settings, World};

const HELP: &str = "batchli-chaos: simulate agents that overload one computer, with and without Batchli

  --days N             simulated days for each seed (14)
  --seeds N            how many seeds (20)
  --threads N          threads of this computer to use (2)
  --load X             how often agents submit experiments, relative to the default (1)
  --agents N           a fixed number of agents (5 to 20, chosen by the seed)
  --memory GIB         memory of the simulated computer (128)
  --session-crash P    how likely full memory takes the whole session down; otherwise only the largest process and its
                       agent are lost (0.1)
  --each               also print every seed, to compare two versions of Batchli
  --night-watch        somebody can restart the computer at night too
  --patience S         how long a large job waits until smaller ones may no longer pass it, in Batchli (its default)
  --journal FILE       instead of a simulation: the jobs recorded in this journal, scheduled anew by this version with the
                       settings of this computer. With it only --patience, --no-tentative, --no-raise and
                       --seeds, for shifted repetitions, are possible
  --no-tentative       no job starts in memory that others were granted but do not use
  --no-raise           no job gets a larger cap while it runs";

const SCENARIOS: [(&str, Scenario); 5] = [
    ("without, 1 in 4 does not look", Scenario { batchli: false, bypass: 0.0, careless: 0.25 }),
    ("without, 1 in 20 does not look", Scenario { batchli: false, bypass: 0.0, careless: 0.05 }),
    ("without, all look first", Scenario { batchli: false, bypass: 0.0, careless: 0.0 }),
    ("with, 1 in 20 goes around it", Scenario { batchli: true, bypass: 0.05, careless: 0.25 }),
    ("with Batchli", Scenario { batchli: true, bypass: 0.0, careless: 0.0 }),
];

struct Options {
    settings: Settings,
    seeds: u64,
    threads: usize,
    each: bool,
    journal: Option<std::path::PathBuf>,
}

fn options() -> Result<Options, String> {
    let computer = Computer { memory: 128.0 * GIB, swap: 8.0 * GIB, threads: 32 };
    let settings = Settings { computer, days: 14.0, load: 1.0, agents: None, session_crash: 0.1, night_watch: false, patience: None, tentative: true, raise_caps: true };
    let mut o = Options { settings, seeds: 20, threads: 2, each: false, journal: None };
    let mut words = std::env::args().skip(1);
    // The first word that a journal has no use for.
    let mut simulated = None;
    while let Some(word) = words.next() {
        if !["--journal", "--patience", "--no-tentative", "--no-raise", "--seeds"].contains(&word.as_str()) {
            simulated.get_or_insert_with(|| word.clone());
        }
        if word == "--night-watch" {
            o.settings.night_watch = true;
            continue;
        }
        if word == "--no-tentative" {
            o.settings.tentative = false;
            continue;
        }
        if word == "--no-raise" {
            o.settings.raise_caps = false;
            continue;
        }
        if word == "--each" {
            o.each = true;
            continue;
        }
        if word == "--journal" {
            o.journal = Some(words.next().ok_or("--journal needs a file")?.into());
            continue;
        }
        if word == "--help" {
            println!("{HELP}");
            std::process::exit(0);
        }
        let value: f64 =
            words.next().and_then(|v| v.parse().ok()).ok_or_else(|| format!("{word} needs a number. See --help"))?;
        let whole = || if value >= 1.0 && value.fract() == 0.0 { Ok(value as u64) } else { Err(format!("{word} needs 1 or more")) };
        match word.as_str() {
            "--days" if value > 2.0 && value <= 3660.0 => o.settings.days = value,
            "--seeds" => o.seeds = whole()?,
            "--threads" => o.threads = whole()? as usize,
            "--agents" => o.settings.agents = Some(whole()?),
            "--load" if value > 0.0 && value <= 100.0 => o.settings.load = value,
            "--memory" if value >= 16.0 => o.settings.computer.memory = value * GIB,
            "--patience" if value >= 0.0 => o.settings.patience = Some(value),
            "--session-crash" if (0.0..=1.0).contains(&value) => o.settings.session_crash = value,
            _ => return Err(format!("{word} {value} is not possible. See --help")),
        }
    }
    match simulated {
        Some(word) if o.journal.is_some() => {
            Err(format!("{word} is for simulations. --journal takes the settings and the memory of this computer. See --help"))
        }
        _ => Ok(o),
    }
}

/// Runs every scenario with every seed. `result[scenario][seed]`.
fn simulate(o: &Options) -> Vec<Vec<Outcome>> {
    let total = SCENARIOS.len() * o.seeds as usize;
    let tasks = Mutex::new(0..total);
    let mut results: Vec<Vec<Option<Outcome>>> = vec![vec![None; o.seeds as usize]; SCENARIOS.len()];
    let (begin, mut told, mut done) = (Instant::now(), Instant::now(), 0);
    std::thread::scope(|scope| {
        let (send, receive) = mpsc::channel();
        for _ in 0..o.threads {
            let (send, tasks) = (send.clone(), &tasks);
            scope.spawn(move || loop {
                let Some(t) = tasks.lock().expect("not poisoned").next() else { return };
                let (scenario, seed) = (t % SCENARIOS.len(), t / SCENARIOS.len());
                let outcome = World::new(o.settings, SCENARIOS[scenario].1, seed as u64 + 1).run();
                if send.send((scenario, seed, outcome)).is_err() {
                    return;
                }
            });
        }
        drop(send);
        while done < total {
            match receive.recv_timeout(Duration::from_secs(5)) {
                Ok((scenario, seed, outcome)) => {
                    results[scenario][seed] = Some(outcome);
                    done += 1;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            if told.elapsed() >= Duration::from_secs(60) {
                told = Instant::now();
                let spent = begin.elapsed().as_secs_f64();
                let left = spent / f64::from(done.max(1) as u32) * (total - done) as f64;
                let crashes = |s: usize| results[s].iter().flatten().map(|o| o.crashes).sum::<u32>();
                let last = SCENARIOS.len() - 1;
                eprintln!(
                    "{done} of {total} done, {spent:.0} s spent, about {left:.0} s left; crashes so far: {} without, {} with",
                    crashes(0),
                    crashes(last)
                );
            }
        }
    });
    eprintln!("{total} simulations of {} days in {:.1} s", o.settings.days, begin.elapsed().as_secs_f64());
    results.into_iter().map(|r| r.into_iter().map(|o| o.expect("a simulation did not finish")).collect()).collect()
}

fn quantile(values: &mut [f64], q: f64) -> f64 {
    if values.is_empty() {
        return f64::NAN;
    }
    values.sort_by(f64::total_cmp);
    values[((values.len() - 1) as f64 * q).round() as usize]
}

type Measure = (&'static str, usize, fn(&Outcome, f64) -> f64);

/// Name, decimals, and the value for one seed and a number of days.
const MEASURES: [Measure; 16] = [
    ("session crashes per week", 1, |o, d| f64::from(o.crashes) * 7.0 / d),
    ("memory exhausted per week", 1, |o, d| f64::from(o.exhausted) * 7.0 / d),
    ("agents lost per week", 1, |o, d| o.agents_lost as f64 * 7.0 / d),
    ("computer down, % of time", 1, |o, d| o.down / (d * 864.0)),
    ("swapping, % of time", 1, |o, d| o.swapping / (d * 864.0)),
    ("experiments finished per day", 0, |o, d| f64::from(o.finished) / d),
    ("useful work, % of computer", 1, |o, d| o.useful / (d * 864.0)),
    ("work lost, % of all work", 1, |o, _| 100.0 * o.wasted / (o.useful + o.wasted).max(1.0)),
    ("turnaround, median, s", 0, |o, _| quantile(&mut o.turnaround.clone(), 0.5)),
    ("turnaround, 95 %, s", 0, |o, _| quantile(&mut o.turnaround.clone(), 0.95)),
    ("turnaround, longest, s", 0, |o, _| quantile(&mut o.turnaround.clone(), 1.0)),
    ("ended at the cap per day", 1, |o, d| f64::from(o.capped) / d),
    ("ended to free memory per day", 2, |o, d| f64::from(o.relieved) / d),
    ("started tentatively per day", 1, |o, d| f64::from(o.tentative) / d),
    ("caps raised per day", 1, |o, d| f64::from(o.raised) / d),
    // The harm that tentative jobs could do: the kernel ends another job because the pool is full.
    ("others ended, full pool/week", 2, |o, d| f64::from(o.innocent) * 7.0 / d),
];

fn report(o: &Options, results: &[Vec<Outcome>]) {
    let s = &o.settings;
    let agents = results[0].iter().map(|r| r.agents);
    println!(
        "{} seeds, {} days each, load {}, {} to {} agents, {:.0} GiB of memory, {} threads",
        o.seeds,
        s.days,
        s.load,
        agents.clone().min().unwrap_or(0),
        agents.max().unwrap_or(0),
        s.computer.memory / GIB,
        s.computer.threads
    );
    println!("Median of the seeds, and the range from 10 % to 90 % of them.\n");
    for (i, (name, _)) in SCENARIOS.iter().enumerate() {
        println!("{}: {name}", (b'A' + i as u8) as char);
    }
    print!("\n{:<30}", "");
    (0..SCENARIOS.len()).for_each(|i| print!("{:>24}", (b'A' + i as u8) as char));
    println!();
    for (name, decimals, measure) in MEASURES {
        print!("{name:<30}");
        for outcomes in results {
            let mut values: Vec<f64> = outcomes.iter().map(|x| measure(x, s.days)).collect();
            let [low, middle, high] = [0.1, 0.5, 0.9].map(|q| format!("{:.decimals$}", quantile(&mut values, q)));
            print!("{:>24}", format!("{middle} ({low}-{high})"));
        }
        println!();
    }
    println!("\nThe same seed compared, useful work with Batchli divided by that of the other:");
    let last = &results[SCENARIOS.len() - 1];
    for (i, outcomes) in results[..SCENARIOS.len() - 1].iter().enumerate() {
        let mut ratios: Vec<f64> = last.iter().zip(outcomes).map(|(b, x)| b.useful / x.useful).collect();
        let more = ratios.iter().filter(|r| **r > 1.0).count();
        let [low, middle, high] = [0.1, 0.5, 0.9].map(|q| quantile(&mut ratios, q));
        println!("{}  {middle:.2} ({low:.2}-{high:.2}), more in {more} of {} seeds", (b'A' + i as u8) as char, o.seeds);
    }
}

/// One line for each scenario, seed and measure.
fn report_each(o: &Options, results: &[Vec<Outcome>]) {
    for (i, outcomes) in results.iter().enumerate() {
        for (seed, outcome) in outcomes.iter().enumerate() {
            for (name, _, measure) in MEASURES {
                let letter = (b'A' + i as u8) as char;
                println!("each\t{letter}\t{}\t{name}\t{}", seed + 1, measure(outcome, o.settings.days));
            }
        }
    }
}

fn main() {
    match options() {
        Ok(Options { journal: Some(path), settings, seeds, .. }) => {
            if let Err(e) = replay::main(&path, &settings, seeds) {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
        Ok(o) => {
            let results = simulate(&o);
            report(&o, &results);
            if o.each {
                report_each(&o, &results);
            }
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    }
}
