# Batchli: design

Status: early code for stage 1, unit-tested only. Licence: Apache 2.0. Language: Rust. Platform: Linux with cgroup v2 and systemd;
helpers may also be Macs. Revision 5, 2026-12-24. Where the documents differ, this one decides,
except for the commands: those are in [CLIENT.md](CLIENT.md), chosen by asking agents which ones they expect.

## 1. Purpose

Run many batch computations, submitted mostly by AI agents, on one main computer with the help of a few others, so
that:

1. **The computer stays alive and usable.** No job can take down the desktop, an agent session or another job.
2. **Experiments stay easy to write.** An ordinary program that handles one item is a good job.
3. **The most precious project gets most of the machine**, and small jobs of other projects fill the rest.
4. **The newest question is answered first.** Old experiments lose relevance as new ones arrive.
5. **Humans can see the plan and intervene.**

### Words

| Word | Meaning |
|---|---|
| Item | One input, handled by one process |
| Job | What the service starts and limits: one item, or one `batchli run` command |
| Attempt | One try at a job. Attempts are numbered from 1 |
| Experiment | A named question, asked in one or more generations |
| Generation | One list of items under one program, whose fixes may change its version. The newest matters most |
| Batch | Another word for a generation, seen as work to do. A batch id names one generation |
| Pool | The resources of a computer that jobs may use |
| Reserve | The rest, kept free for people, agents and the operating system |
| Cap | A limit that the kernel enforces |
| Grant | What the service asks a job to stay within, a little below the cap |
| Reservation | A place kept for a large job that waits: a computer and a predicted start (6.3). It ends when the job starts |
| Lease | How long a helper may go on with its jobs without hearing from the main computer: 300 s, renewed all the time (9) |

### The failure this answers

Uncontrolled background jobs drove the load average above 700 and filled memory and disk. The windowing session
crashed and took all agent sessions with it. Two mechanisms matter:

- **Multiplied parallelism.** Every program assumes that it owns all hardware threads: 22 programs with 32 threads each
  give a load of about 700.
- **Shared fate.** A terminal tab, its agent and the agent's jobs share one control group. `systemd-oomd` kills whole
  groups, so a greedy job takes its agent with it.

### Not goals

| Not | Meaning | Instead |
|---|---|---|
| A cluster manager | One main computer and a few helpers (section 9). No shared file system, no containers, Linux only, except on some later helpers ([LATER.md](LATER.md)) | A cluster scheduler |
| A workflow engine | No workflow language. One run can wait for another (`--after`), and no more | A script or agent calls `wait`, then submits the next step |
| A security boundary | Limits stop accidents, not hostile programs. All clients have the same rights | Separate accounts or virtual machines |
| An experiment designer | It stores results and counts comparisons. It does not choose experiments, judge them or call AI models | The agent or the human |
| A service manager | Only work that ends. No servers, no timed tasks | systemd |

Hosting agent sessions would be an exception to the last row (see section 14).

### What exists already

| Tool | What it already does | What is missing for this purpose |
|---|---|---|
| `systemd-run`, slices | Hard caps for single commands | A queue, shares, results |
| Slurm, HTCondor | Queues, caps, fair shares, many computers | Works from limits that users declare; built for administered clusters, not for a desktop with agents |
| Stock systemd settings, by hand | A capped group for agents' commands, guaranteed memory for the desktop, jobs as first victims | Everything that needs a queue. This is the baseline to beat, and stage 0 |
| GNU parallel | One process per item, resuming, remote computers over SSH | One caller at a time: nothing is shared between agents |
| Snakemake, Nextflow | Dependencies, skipping finished work | Protection of the desktop, priority between projects |
| HyperQueue, pueue | Light queues, written in Rust | Learned memory caps, generations, containment of unsubmitted work |

New here is the combination: containing work that nobody submitted, learning limits instead of asking for them, and
letting old generations fade.

## 2. Writing an experiment

### 2.1 The normal way: one program, one item

```
batchli run --name generate ./generate --seed {} :::: items.txt
```

Each line of `items.txt` is one item and replaces `{}`. Each item runs as its own process. The program handles its item
and exits. The item is passed as it is, without a shell, so spaces and quotes in it are safe. The service provides
everything else, with no code in the experiment. For several parameters, separate them with tabs and use `{1}`, `{2}`
and so on:

| Property | How the service provides it |
|---|---|
| Parallel width | Runs more or fewer processes as resources change |
| Checkpoints | Skips finished items after an interruption |
| Progress | Counts finished items |
| Fair partial results | Shuffles the items |
| Comparison between versions | Matches the same items across versions |
| Memory limits | Learns the need per item, and retries with a larger cap |

To report results, the program prints a line on stderr with any keys it likes:

```
@batchli score=0.913 bytes=48211
```

### 2.2 Promises to the experiment's author

1. **The program also runs without the service.** `@batchli` lines are then just text, and every `BATCHLI_` variable is
   optional.
2. **Nothing has to be declared.** The project defaults to the enclosing repository, the experiment to the program's
   name (for `python3 sweep.py` and other interpreters, the script's name), threads to 1, and memory to a learned value.
   `--name NAME` sets another name.
3. **Every item has its own output directory**, `$BATCHLI_OUTPUT_DIR`. It appears under its final name only when the
   item succeeds, so half-written results are never mistaken for finished ones.
4. **The adaptive interface (section 4) is for special cases only.**

### 2.3 A single command

`batchli run -- ./train --config a.toml` behaves like the command itself: same output, same exit code. It first prints
its job id on stderr, and says there when it waits in the queue.

- **The job does not depend on the client.** Ctrl-C at a terminal stops the job. If the client disappears in any other
  way, such as a closed terminal or an agent's time limit, the job continues.
- **Repeating a command does not start it twice.** If the same session submits the same command in the same directory
  while the first is still queued or running, the client attaches to the existing job and says so. `--new` starts a
  second one.
- **A job is not run twice by surprise.** A single command may have effects that must not be repeated, so it is
  restarted only if it was submitted with `--retries N`. Items of a list are always treated as restartable.
- **Jobs do not submit jobs.** A job that calls `batchli run` or `wait` gets an error that says why. Otherwise
  all places could fill with jobs that wait for their own children.

### 2.4 Which form to use

| Case | Form |
|---|---|
| Independent items of about 1 s or more | `batchli run` with items, nothing else |
| Items much shorter than 1 s | Let one item stand for a group of them |
| Slow start, such as loading a model; or a large shared cache | Adaptive job with `batchli-worker` |
| One long computation | `batchli run --retries 3`, with checkpoints in `$BATCHLI_STATE` |

### 2.5 Results

- Each batch has one results file with a row per item: the item, the reported keys, and what the service knows: job,
  generation, attempt, submitter, times of submission, start and end (UTC), arguments, program version, input hashes,
  computer, memory cap, cores, exit status, cause of failure, CPU time, elapsed time and peak memory.
- The service's own columns start with `batchli_`. Programs may not report keys that start with it, or the protocol keys
  of section 4.1.
- One item may report up to 64 keys. A repeated key keeps its last value and a thinned history. Anything beyond the
  limit is dropped, and the digest says so once.
- An item's identity is its text (plus an occurrence number for repeated lines), not its position in the file.
- `$BATCHLI_SEED` is derived from the item's identity, so that it is the same in every version of the program.
- An item may run twice, but **only one attempt counts**: the first one that the main computer's journal records as
  complete (section 8.1). Effects outside `$BATCHLI_OUTPUT_DIR` are the program's own responsibility.
- An experiment that compares by `score` declares its direction with `--maximize score` or `--minimize score`. A score
  that is not a number counts as a failure. Without a direction, scores are shown but not called better or worse.

### 2.6 Where things are stored

```
<root>/projects/<project>-<hash>/<experiment>/g<generation>/{results.tsv,log}
<root>/projects/<project>-<hash>/<experiment>/g<generation>/<item>/state
<root>/projects/<project>-<hash>/<experiment>/g<generation>/<item>/a<attempt>/{output,stdout,stderr,order}
```

`<root>` is `/var/lib/batchli`, or `$XDG_STATE_HOME/batchli` for a user service. The journal, program versions and
learned history have their own directories beside the projects. `state` belongs to the item, not to the attempt, so the
next attempt continues from it. A helper copies finished checkpoints back to the main computer.

`<item>` is the item's text. When that is not a good file name, or occurs twice, a part of the item key follows. The key
is a hash of the item's identity. `order` has the exact command, directory and variables of the attempt.

| Record | Kept | Deleted first when disk is short |
|---|---|---|
| Scratch files | Until the attempt ends | - |
| Checkpoints | Until the job completes | 1. those of faded generations |
| Outputs of failed attempts | 7 days | 2. |
| Logs | 30 days, with a size limit | 3. |
| Program versions and declared inputs | While a queued, stopped or running job, or a batch marked `--keep`, needs them; those of failed items 7 days | 4. the others. The service's log notes the deletion |
| Input log for replay (section 12) | 30 days | 5. |
| Outputs of finished items | Until a human or agent deletes them, with `batchli delete` | Never automatically |
| Results files, journal of past jobs, old plans | Always, compacted | Never automatically |

`--keep` protects every record of a batch.

- **Times count from the end of the run,** so nothing of a run that still works is touched.
- **While the disk is so full that nothing starts,** outputs of failed attempts are kept for 1 hour, and if that is not
  enough, logs for 1 day. Something that has just failed can still be examined.
- **`delete NAME`** removes the files of ended versions of an experiment, `--old` those of all but the newest. The log and
  the results stay. It is refused for the work of others, also after it has ended, and while a run that was submitted with
  `--after` may still read the files.
- **A `retry` after the copy of the program is gone** copies it again if it is still the same, and is refused otherwise.
- **Deleting never delays the service.** Files are renamed into `<root>/trash`, and a thread with the lowest priority for
  processor and disk deletes them.

## 3. Parts

Parts with a stage in brackets do not exist yet, see section 13.

| Part | Role |
|---|---|
| `batchli-core` | Protocol, scheduling rules, simulation. Pure: no clock, files, threads or system calls. |
| `batchlid` | The service: admits, starts, measures, caps and stops jobs. |
| `batchli-contain` (stage 1) | The small wrapper of section 5.4. It depends on almost nothing, because every agent command passes through it. |
| `batchli` | Command line client. |
| `batchli-top` | Allocations and progress in the terminal. With stage 4 also the timeline, then started by `batchli timeline` too. |
| `batchli-view` | The same as a page in the browser (WebAssembly). |
| `batchli-relay` | Serves that page on the local machine and relays its messages. |
| `batchli-worker` (stage 5) | Optional crate for adaptive jobs: worker pool, progress lines, checkpoints. |

`batchli-core` maps (state, configuration, time, seed) to decisions. The same code schedules in the service, predicts in
the viewer, and runs in tests over thousands of simulated days. Keeping it pure is the one structural decision that is
hard to add later.

- **All decisions are in `batchli-core`,** including admission, shrinking, reactions to pressure, leases and which job
  to stop. They are functions of measurements and time. `batchlid` only measures and acts, so the simulation tests the
  real rules.
- **One estimator** in `batchli-core` owns everything learned. It answers "how much memory, how long?" with a range, and
  is updated with each outcome. Other sections only ask it.
- **Same input, same decisions,** natively and in the browser. `batchli-core` uses its own mathematical functions in
  Rust, not those of the platform, and a test compares both builds.
- `batchlid` is one program with two roles, main and helper. Everything that touches the kernel is behind one interface,
  which also says what a computer can enforce. A computer without hard caps needs wider margins (LATER.md).

**Scale.** The design aims at 1,000,000 queued items and 100,000 items in one batch. The scheduler therefore works on
batches and draws items from a fixed shuffled order, and its cost per decision does not grow with the number of items.

## 4. The adaptive interface

One grammar everywhere: `key=value`, with plain numbers in unprefixed SI units (seconds) and bytes. No library is
needed.

### 4.1 Job to system: lines on stderr

| Key | Meaning |
|---|---|
| `done`, `total` | Finished and total work items inside this job |
| `memory_min`, `memory_want` | Least memory that works, and the most that is useful |
| `revision` | "I have adapted to this revision of the control file" |
| `checkpoint` | "This checkpoint is safely on disk" |
| anything else | A result, stored in the results file. Names use `a-z`, `0-9` and `_` |

A line starts with `@batchli` and is written with one `write` of at most 4096 bytes. Long jobs report about once every
60 s. Jobs report facts; the system estimates the remaining time.

Pairs are separated by single spaces. A value contains no space; `%20` stands for one. A number is written as in JSON,
so `NaN` is not a number. A line that breaks these rules is ignored and mentioned once in the digest.

### 4.2 System to job: the control file

Its path is in `$BATCHLI_CONTROL`:

```
revision=7
cores=8
cores_used=7.6
memory=12000000000
memory_used=10400000000
vram=0
disk=20000000000
disk_used=3100000000
checkpoint=5
stop=0
```

- It holds **current state, not messages**. A job that misses updates still reads the right values.
- It is replaced atomically by rename, so a job reopens it by path at each read. Unknown keys are ignored.
- `revision` increases only when a granted limit changes, not when a measured value does. `cores`, `memory`, `vram` and
  `disk` are grants, not caps.
- `checkpoint=5` means "have at least checkpoint 5 saved". `stop=1` means "save your
  state and exit with code 75".

### 4.3 Environment

| Variable | Meaning |
|---|---|
| `BATCHLI_OUTPUT_DIR` | Output directory of this item |
| `BATCHLI_SEED` | Seed derived from the item |
| `BATCHLI_STATE` | Private directory that survives restarts, for checkpoints |
| `BATCHLI_CONTROL` | Path of the control file |
| `TMPDIR` | Scratch directory on disk. Not `/tmp`, which may be held in memory |
| `OMP_NUM_THREADS`, `RAYON_NUM_THREADS` | Thread grant, for programs that know nothing else |

### 4.4 How an adaptive job behaves

- **Worker pool.** After each item, a worker compares the pool size with `cores`: it exits, starts another worker, or
  takes the next item. Items of 1 s to 10 s give a good reaction time.
- **Memory** divides into base + workers × memory per worker + cache. The system sets the total and the job chooses the
  split, because only the job knows what a cache miss costs. Before starting a worker, it checks that `memory_used`
  plus one worker's need fits in `memory`.
- **Results do not depend on the pool size.** Items are seeded by identity and combined in a fixed order.
- A job whose results depend on a size, such as a training batch size, declares that size fixed.

## 5. Resources and enforcement

Reports from jobs are advisory. The kernel's measurements decide.

### 5.1 Limits

- Each job runs in its own control group with a **hard memory cap** and no swap. Polling cannot catch a job that
  allocates gigabytes per second, so the cap is always in place. When it is reached, the whole job is killed
  (`memory.oom.group`), never only one of its processes.
- **A brake below the cap.** `memory.high` is 10 % below it, and at most 2 GiB, because file cache can use less above it. A
  job that reaches the brake is slowed down by the kernel, not killed. In a test with a cap of 1 GiB, 8 threads that wrote to
  new memory at full speed were killed after 0.2 s without a brake, and were still held after 11 s with one. The service looks
  every 0.25 s and then does one of two things:
  - *It raises the cap* to twice its size, or by a quarter if there is not more. The new part comes from the pool, or else is
    lent under the rules for tentative jobs (6.4): the job keeps its place in the pool, but the guard may end it when memory
    is short. Without the raise it would end now. The event `raised` is in the journal before the limit changes, and a
    restarted service sets the limits of such jobs again.
  - *It takes the brake off* if there is no memory, or if the journal cannot be written. The job then finishes below its cap
    or ends there, as without a brake. It never stays slow.

  The brake also helps jobs that only write files. Without it, a job with a cap of 200 MiB that wrote 800 MiB to the disk was
  killed, in 4 of 4 tries, because its cache was full of data that was not on the disk yet. With it, all 3 finished.

  What counts is memory that the kernel cannot take back, so file cache alone raises no cap. If the service is down, jobs at
  their brake are slow until it is back.
- **The hard caps of all running jobs, and of the contained group (5.4), fit in the pool together**, except for what is lent.
- **Admission also checks what is measured.** A job starts only if the memory that is really free covers its cap, since
  memory can stay occupied after a job has ended.
- Each job has its own `/tmp` and `/dev/shm`, removed when it ends. Files there are held in memory and would otherwise
  outlive the job.
- The memory grant is about 10 % below the hard cap, so that a small overshoot is not fatal.
- **Needed memory** means memory that the kernel cannot reclaim: anonymous, shared and kernel memory. File cache is not
  counted, neither in learning nor in the reported peak, because it would make every job that reads files look as if it
  needed its whole cap.
- CPU affinity makes `nproc` report the granted number. A process can undo its affinity, so the kernel's cpuset
  controller or a CPU quota backs it. The number of processes in a job is limited too.
- **Disk speed.** The desktop and the agents have priority through the kernel's I/O cost control (`io.cost`). Plain
  weights have no effect with the usual scheduler for fast drives. Where cost control is missing, jobs get a fixed limit
  on bytes per second.
- **Disk.** File system quotas limit each job where they are available. Elsewhere, free space is checked every second,
  and when it falls below the reserve, nothing new starts and the job that writes fastest is frozen. If records that may
  be deleted (2.6) do not free enough space, it is stopped. The service's own files have space
  allocated in advance, so a full disk cannot damage the queue. No job starts below the reserve.
- **GPU:** one job at a time at first, and only if the graphics memory that is measured as free covers its need and a
  reserve for the desktop. Contained commands may use the GPU too, so their use is measured as well. The kernel's
  device memory controller does not cover every driver, so a VRAM cap cannot be assumed. Several GPU jobs at once
  require learned VRAM needs with a margin.

### 5.2 Changing a grant

- **Grow:** raise the kernel limit, then tell the job.
- **Shrink memory:** tell the job, wait until the release is *measured*, then lower the cap. Lowering it earlier can
  kill an obedient job. Memory goes to another job only after it has been measured as free.
- **Shrink cores:** tell the job. If they are needed at once, narrow the affinity immediately; the pool catches up.
- Grants grow slowly, about once every 60 s per job, and may shrink at once. This prevents oscillation.
- For `batchli run` with items, none of this is needed: the service starts fewer or more items.

### 5.3 When a job does not comply

For most jobs the cap is all there is. An adaptive job whose grant shrinks gets a grace period (initially 10 s), then
restricted CPU time, and is then stopped as in 5.5.

Each program has an **obedience score**: a leaky integrator of its overshoot. Obedient programs get narrow margins;
unruly ones get wide margins and are stopped first. `free()` may not return memory to the operating system until the job
calls something like `malloc_trim`, so an obedient job can look unruly.

### 5.4 Commands that were not submitted

This protects the computer from day one, before any experiment has been changed. Agent sessions, and only they, run
their shell commands through a small wrapper:

1. The agent's tool hook replaces `command` by `batchli-contain command`. For an agent without hooks, its shell is
   replaced by the wrapper.
2. The wrapper asks the service to place it in the contained group, then becomes the command. It adds less than 0.01 s.
3. If the service does not answer, the wrapper asks the user's own systemd manager for a separate group with the
   session's cap. (It cannot enter the shared group itself: the kernel lets only an administrator move a process there.)
   If that fails too, the command is refused with an explanation.

**The group.** All sessions share one hard cap, taken from the pool, because separate budgets would add up to more than
the machine. Each session has its own group inside it, limited to half of the budget, so that one runaway command
cannot use it all. When memory runs out, the session whose group was killed is the one that is told, with the cap, the
memory used and the `batchli` command to use instead. Agents run outside the group and survive.

The group may use only the cores of the pool, with a lower weight than jobs, and the number of its processes is limited.
Its commands see a small thread count in the usual variables, so that an unsubmitted build does not start a thread for
every core.

**What escapes.** Anything that another process starts on the agent's behalf:

| Route | Answer |
|---|---|
| `tmux`, `screen` | The server is started inside the contained group for each agent session |
| `systemd-run --user`, services started on demand | The user manager has a cap of its own for new units |
| `ssh localhost` | The wrapper refuses it |
| Container engine, local model server | A limit of their own, subtracted from the pool |

The service also looks for large processes outside every known group and reports them to the human.

### 5.5 How a job ends, and what happens next

**Ending a job** always concerns its whole control group, so no child process can remain:

- **Stop:** `stop=1` in the control file and `SIGTERM` to every process, a grace period (30 s unless set at submission,
  none under memory pressure), then the kernel kills the group. Unpublished output is discarded; checkpoints are kept.
- **Kill:** the kernel kills the group at once.

**The end is told exactly.** A program that a signal ended is shown with the name of the signal, such as `signal=SIGSEGV`,
and any other with `exit=` and its code. The state of a run after `batchli kill` is `killed with batchli kill by
agent:42`. The word "killed" alone is not used as a state, because it does not tell by what or by whom.

**The one table of outcomes.** Other sections refer to it, and `batchli-core` implements it as one function. "Requeue"
applies only to restartable jobs; others are reported as failed with the cause. If the service ended a job, its reason
counts, whatever the exit code.

| Cause | Recognized by | Then |
|---|---|---|
| `ok` | Exit code 0 | Complete |
| `error` | Any other exit code or signal | Failed, no retry |
| `memory_cap` | The control group's own `oom_kill` count. Only if its cap could not be raised (5.1) | Requeue with twice the cap, or 1.2 times the largest need seen in the batch if that is more, up to what the project may use on any computer |
| `stopped_early` | Exit code 75 | Requeue if `done` or `checkpoint` advanced; otherwise failed |
| `needs_room` | The service stopped it for the reserve, a reservation or another project | Requeue |
| `superseded` | The service stopped it for a newer generation | Back to the queue of its own generation, where it fades (6.3) |
| `disobedient` | The steps of 5.3 | Requeue once, not adaptive |
| `disk` | The disk was nearly full, and this job had written the most | Failed: it would fill the disk again |
| `log_limit` | It wrote more than 1 GiB (a setting) to stdout, stderr and its reports | Failed |
| `lost` | A silent helper, or a crash of the service that left no record | Requeue |
| `suspect` | The computer went down while it ran | Requeue once, alone. After a second time it is held for a human |
| `too_large` | Needs more than its project may use, or than any computer has | Refused at submission, or failed |
| `on_request` | `stop` or `kill` | Not restarted. After `stop`, `resume` continues it |

### 5.6 Protecting the desktop and the agents

The caps protect the computer only while everything outside the pool stays within the reserve. People and agents have
no cap, so three things guard that boundary:

1. **The kernel protects their memory.** The control groups of the desktop and the agents are guaranteed the reserve
   (`memory.min`).
2. **The service watches pressure** on memory, disk and processor in those groups and reacts within about 1 s. It starts
   nothing, and under memory pressure it kills restartable jobs without a grace period, in the order of section 5.7.
   Afterwards nothing starts for 60 s, and the reserve stays larger, returning to normal with a time constant of 3600 s.
   Otherwise jobs would start and be killed in turns.
3. **If memory still runs out,** jobs are marked as the kernel's first victims, before anything of the desktop.

`systemd-oomd` kills whole control groups. The groups of jobs and contained commands therefore lie outside the user's
session, where it does not act on them, and agent sessions are marked as ones to avoid.

**Not covered:** graphics memory, which often cannot be capped, and the escapes of section 5.4 that remain.

### 5.7 Which job is stopped first

One function in `batchli-core` decides this for every reason to stop a job. It never chooses jobs that are not
restartable or are marked `--keep`, unless the computer itself is in danger. Among the others:

1. jobs of the project that uses more than its share,
2. then older generations, unless nearly done,
3. then unruly programs (5.3),
4. then the job that loses the least work since its last checkpoint.

A full disk is the exception: the fastest writer is the cause, so it goes first.

## 6. Scheduling

### 6.1 Shares

Set by a human, in one file:

```toml
[projects.precious]
share = 90

[projects.default]        # all other projects together
share = 10
job_memory_max = 8e9      # bytes
job_cores_max = 2
```

- A project is charged for its **largest** share of any resource (dominant resource fairness), measured as a leaky
  average with a time constant of 3600 s. An idle project therefore builds up no lasting credit.
- Unused share is lent out. Cores can be lent freely. Memory is lent only to adaptive or restartable jobs, which
  includes every `batchli run` with items. When the owner has work that could start, borrowers get no new memory, and
  their restartable jobs are stopped as needed (5.7).
- A project has a limit on queued items (initially 1,000,000). A submission beyond it is refused with the current count.

### 6.2 Interactive reserve

At least 10 % of every resource of the main computer is kept out of the plan for interactive work. A helper that nobody
works at needs only a small reserve for its operating system.

- **Cores** are reserved as whole physical cores, since two hardware threads of one core compete: 2 of 16 cores, for
  example. They are lent while the login manager reports the user as idle. At the first activity, jobs lose these cores
  within 1 s by narrowing their allowed cores, without waiting for items to end.
- **Memory** is the larger of 10 % and measured interactive use plus a margin. It is never lent. Section 5.6 says what
  happens when interactive use grows beyond it.

### 6.3 Order of work

**Between submitters in a project:** equal parts, for each person or agent session that has work waiting. A stream of
new ideas from one agent therefore cannot starve the others.

**Between experiments of a submitter:** the one with the newest generation gets half, and the others divide the rest
equally.

**Within an experiment:** each newer generation halves the weight of the older ones. Relevance decays by generations,
not by hours. A new generation comes from submitting the experiment again with a changed program, or from
`rerun` (7.1). Adding items extends the current generation and runs only the new ones.

**Within a batch:** shuffled order, the same in every generation. Smallest-first is not used here, because it would make
partial results unrepresentative.

**Filling gaps:** when the next job in this order does not fit, smaller and shorter jobs may start.

**Large jobs do not starve.** A job that does not fit gets a reservation: a computer and a predicted start time.

- Reservations hold across all projects, and newer generations do not cancel them. Each project has at most one.
- A job may start in the gap only if a cautious prediction (the 90 % quantile) says it ends in time, or if it fits beside
  the large job. A job without a prediction may start only if it fits beside it.
- **A job is never stopped because our prediction was wrong.** The reservation moves instead, and no more jobs are
  let into the gap until the large job has started. Its wait is thus bounded by the jobs already running.

Very old queued jobs expire, visibly, with their command lines kept; `resume` brings them back. `--keep` exempts
baselines and important runs from all of this.

### 6.4 How many jobs at once

There is no fixed number. A job starts when all its resources fit. The system learns each program's speed at different
widths and memory sizes, and gives free resources where they add the most progress within the shares. It stops adding
jobs when total progress no longer rises, for example because memory bandwidth is saturated. How to add up the progress
of different programs is an open question (section 14); until then, only cores and memory limit the number.

Illustration for 16 physical cores with 32 hardware threads, with a pool of 28 threads and 100e9 bytes:

| Project | Jobs | Each (hard cap) | Total |
|---|---|---|---|
| precious | 5 | 5 threads, 17e9 bytes | 25 threads, 85e9 bytes |
| others | 3 | 1 thread, 3e9 bytes | 3 threads, 9e9 bytes |

The remaining 6e9 bytes are the budget of the contained group (5.4).

**Tentative jobs.** Caps have margins, unknown programs get a generous first cap, and agents ask for too much: on the
first recorded day 60 % of the granted memory was never used. When an item does not fit for want of memory, it may start
tentatively, outside the sum of the caps:

- *When:* `least_free_memory` (10 % of the computer) and a margin of 5 % of the pool stay free after all jobs have grown as
  expected. The pool does not matter: together the jobs may use more. A running job is expected to grow to the largest need
  seen of its program; after 60 s an unknown one to twice its use; one with `--mem` to its full amount, because it may need
  file cache, which counts as available.
- *Which:* items that may run twice, without a GPU, not `--exclusive`, and not predicted to take more than an hour.
  They hold threads like all others, and may not delay a large job that waits.
- *The end:* when less than `least_free_memory` is available, the youngest go first, with the cause `needs_room`. Such an
  item never starts tentatively again, so it cannot be ended for ever. The caps of tentative jobs hold back no others, and
  the kernel prefers them if it is faster than the service.
- *The guard:* eight threads can take 11 GiB in one second, so the rounds of the service are too slow. A thread of its own
  reads the available memory, every 0.1 s when much is left and every 0.005 s near the limit, so that a program that takes
  20 GiB/s cannot pass it unseen. It ends jobs through `cgroup.kill`, without systemd. In a test the first job was gone within 0.01 s
  after the limit was passed, and memory fell 0.2 GiB below it. If this thread fails, nothing starts tentatively.
- *Signals of the kernel:* a trigger on `/proc/pressure/memory` also wakes the guard when all tasks stall, which shows a
  shortage that the available memory hides. It cannot replace the reading: for ordinary users the kernel looks only once
  in 2 s. It also tells of stalls that did not happen, so the guard compares the kernel's count of the stalled time, and it
  ends one job only if less than twice `least_free_memory` is available.
- *What it brought:* 40 replays of the first recorded day, with submissions shifted by up to 60 s, had a mean wait for the
  first start of 22 s instead of 102 s, and it was shorter in all of them. Work lost to kills was 27600 s instead of 24900 s.
- *Larger caps for running jobs* (5.1) are lent in the same way. Such a job is expected to grow by a quarter of its use. When
  the guard's rule counts what must stay free, it counts what was asked for, not the raised cap: otherwise a job of 7.6 hours
  would have been ended in a replay while 45 GiB were free.

### 6.5 Timing measurements

Shares bound cycles, not interference: memory bandwidth, shared cache and heat are still shared. A job marked
`--exclusive` runs alone while other jobs are frozen. Its project is charged for the whole computer meanwhile, and a run
longer than 600 s needs a human's consent. Frozen jobs keep their memory, so the
exclusive job must fit beside them.

It is pinned to the same cores every time. Some processors have several level 3 caches, possibly of different sizes, so
placement alone can change a timing. CPU time is recorded for every job.

### 6.6 Useful answers from unfinished batches

- Generations are compared on the items both have finished. Items that one version finished and the other failed are
  counted separately. Items of the old generation that were interrupted stay in its queue, since dropping them would
  remove the slow ones from the comparison.
- The digest shows counts ("newer is better on 41 of 50 shared items"). The service never stops a batch because of its
  scores. That decision belongs to an agent or a human.
- Slow items finish last, so early results favour fast ones. Reports count items still running, failed or timed out.

### 6.7 Peeking and stopping early

An agent can look at an unfinished experiment and stop it when the rest would add nothing.

```
batchli results generate
batchli wait generate --count 50
batchli stop generate --reason "worse than version 7 on almost every item"
```

`results` returns a short digest at once and never disturbs the running work:

```
question=Is the new filter better than version 7?
done=60
total=200
running=8
failed=1
shared=58
better=6
worse=52
final_better_low=8
final_better_high=41
looks=3
time_left_low=3900
time_left_high=9800
rows=/var/lib/batchli/precious/generate/g8/results
next=batchli stop generate --reason "..." or batchli wait generate
```

- **It answers "can the rest change the conclusion?"** `final_better_low` and `final_better_high` are a predicted range
  for the final count of better items. Shuffled order makes this prediction possible. Here even the high end is far
  below half of 200, so the remaining items cannot be expected to change the answer.
- **The range is cautious.** Finished items are not quite a fair sample, because slow ones are missing. Items that have
  started but not finished, and failed ones, therefore count as unknown, in both directions.
- **The numbers above only illustrate.** The method is not chosen yet (section 14), and no range is shown before a
  simulation confirms that it is right as often as it claims, also under repeated looks.
- **It shows what is missing:** items still running, failed or timed out, since slow items may differ from quick ones.
- **One long computation** has no items. It prints `score` repeatedly, and `results` returns a thinned curve over time.
- **No polling.** `wait --count 50` returns when 50 items are finished, or earlier if the batch fails or ends.
- **The question is optional.** `--question` stores one sentence at submission. It reminds an agent that has lost its
  context what the experiment was for, and tells a human the same.
- **A mistaken stop is cheap.** `stop` keeps all results, and `batchli resume generate` continues with the unfinished
  items. Agents should use `stop`, not `kill`.
- **The record stays honest.** Results are marked as stopped early, with the reason and the number of looks. The
  predicted range must stay valid under repeated looks; until it does, the digest shows only the counts.
- **Protected work.** `stop` refuses work marked `--keep` unless `--force` is given.

The service informs, and the agent decides. "Clearly worse" is not the same as "no new information": a losing experiment
may still show *where* it loses, and only the agent knows whether that matters.

### 6.8 Learning

- Duration, memory, speed-up and overshoot are learned per program with leaky integrators and regularized fits.
- Run times are assumed heavy-tailed. Predictions are ranges, not single numbers. Without history there is no estimate,
  and replies say `estimate=none`.
- **The first cap** aims at fewer than 1 % of items reaching it. It is the largest need seen so far times a margin, not
  an average. A leaky integrator lets old maxima fade.
- **Need is sampled** every second, because the kernel records no peak without file cache. Short peaks are missed, which
  the margin must cover. The kernel's own peak, which includes cache, gives an upper bound.
- **History belongs to** a program's name and its argument pattern (with `{}` in place). A new version starts from its
  predecessor's history with the margin raised to 1.5, until about 10 of its items have finished.
- Prediction errors are pooled with a 3-norm, between the mean and the maximum.
- **Statistics for the authors** are gathered in the file `statistics`, apart from the journal, because losing them does no
  harm: the settings in force; once a minute the memory and threads granted, used and free, the pressure on processors,
  memory and disk, and the seconds that each run waited for each reason; the mean and the peak memory of each job, and
  when the peak came; and refused commands, which show what agents expect. `batchli statistics` summarizes them. It
  makes the predictions anew from the journal, so a changed estimator can be judged on old data. A change of the scheduler
  is tried on recorded jobs with `batchli-chaos --journal`.
- Learning beyond simple averages runs as an ordinary low-priority job, never inside the service.

## 7. Programs and checkpoints

### 7.1 Replacing a binary

```
batchli update generate --program target/release/generate
```

- The service keeps its own copy of each version, identified by hash, and binds an item to a version **when it starts**.
  A rebuild alone changes nothing.
- All queued work of the named experiment gets the new version and keeps its ids, arguments and places. Running
  items keep their version. `--previous` goes back.

There are two kinds of change:

| Change | Command | Effect |
|---|---|---|
| A fix that leaves finished results valid | `batchli update` | The same generation continues with the unfinished items |
| A new idea to compare with the old one | `batchli rerun` | A new generation starts from the first item, in the same order, and the old one fades |

Only the second can be compared with the old version, because a comparison needs items that both have finished.

- **Trial:** one item runs first. The rest are released at its first success or after the
  median run time of the previous version (60 s if unknown) without failure, so that a long item does not block the
  batch. If it fails, the rest are held and the agent gets one message.
  `resume` releases them.
- Every result records its version, and digests state any mix of versions.
- Scripts, configuration and data can still change while work is queued. Files declared with `--input` are copied
  at submission, updated together with the binary, and their hashes are recorded with the results. Undeclared
  ones are a known risk.

### 7.2 Checkpoints

- For `batchli run` with items, finished items are the checkpoint, and nothing else is needed.
- For one long computation submitted with `--retries N`, the system runs **the same command again**. The job
  continues from `$BATCHLI_STATE`, or starts from the beginning if it is empty. It saves its own state, including any
  random generator state.
- A save goes to a temporary file, then `fsync`, then rename. The previous checkpoint is kept.
- The interval follows Young's formula, `sqrt(2 × save time × mean time between failures)`. Only unannounced failures
  count: crashes, power loss, memory kills, lost helpers. When the service itself stops a job, it asks for a checkpoint
  first. The formula holds while a save is much shorter than the time between failures.
- A checkpoint carries a fingerprint of program, arguments and inputs. A mismatch refuses to resume.
- Saves are staggered. Obsolete checkpoints are the first files deleted when disk space is short.

## 8. The service

- A system service, started at boot, running jobs as the user. It does not depend on a desktop or a terminal.
  A user service with "linger" is the alternative without administrator rights, with weaker isolation.
- **If the service crashes, jobs continue.** The kernel holds their caps, and the restarted service adopts them through
  their control groups. Jobs write to files, not pipes, because a broken pipe would kill them.
- **If the service fails**, systemd restarts it, with growing pauses. After five failures within 600 s it stays down and
  sends the human one notification. Running jobs keep their caps meanwhile. If its main loop reports nothing for 300 s,
  systemd starts it again too. It never waits for systemd longer than 60 s.
- **If the service is down, clients say so and fail.** They show its state and the command that shows its log. They
  never start the work uncapped instead.
- **No crash loops.** Jobs that were running when the machine went down are `suspect` (5.5) and return one at a time,
  with their usual caps.
- **Secrets.** Agents' environments may contain keys. Only an allowed list of variables is stored with a job; others
  must be named explicitly. The journal and the orders of jobs contain only their names. The values are in one private
  file for each run, which is deleted when the run has nothing left to do. `retry` and `rerun` then need them again.
  A key that is written into the command itself is stored like the rest of the command.
- The service has a fixed memory budget and protection from the out-of-memory killer.
- GPU access must not depend on the desktop session: the account may need membership in the group that owns the device.
- Agent sessions must not share a control group with a terminal tab or with jobs. Whether the service hosts them is open
  (section 14).

- **A full disk must not disarm the service.** Each job reserves the space for its exit record before its program
  starts. The journal has 16 MiB set aside, which it gives up when the disk is full. Jobs are ended for memory, for disk
  space or on request even when nothing can be written; only starts wait until the journal works again.
- **Logs are for agents that debug.** `batchli logs NAME ITEM` shows at most 4 KiB of each output, without overwritten
  progress bars and repeated lines, the paths for more, and at most ten lines about what the service did to the item.
- **They also work with grep.** Folders are named after the project, the experiment and the item's text, and each line
  of a log names its run, item and attempt, so that a match explains itself.
- **Every action is explained** in the `log` of its run: starts, ends and requests, with who asked, and for jobs that the service
  ended, the measurements, the limit and the rule that chose them. `<root>/log` has the same without routine starts
  and ends, for the whole service. Each log has at most two files of 16 MiB. Warnings and
  errors also go to the system journal with their level; what the service did to save the computer is `critical`, which
  the system journal writes to disk at once. Routine lines about each job are kept out of the system journal.

### 8.1 The journal

One append-only journal on the main computer is the only truth about the queue and about completed items. A helper
keeps a small journal of its own, for its leases and loans only.

1. Record the intent: job, attempt, version, computer, cap.
2. Create the control group, named after the job and attempt, with its cap.
3. Start the process inside it.
4. Record that it started.
5. When it ends, record the outcome. **This one entry completes the item**, and makes its output and its results row
   valid together. Any later attempt of the same item is discarded, wherever it ran.

**On disk first.** Each entry is forced to disk (`fsync`, several entries together where possible) before the next step,
before a client gets its reply, and before a helper may delete a result. Output gets its final name only after step 5;
recovery finishes or undoes a rename that was interrupted.

**After a crash,** the service compares the jobs of the main computer with the journal:

| Found | Meaning |
|---|---|
| A group with processes and an intent | Still running: adopted, with its cap and attempt number |
| No processes, but an exit record | Ended meanwhile. A tiny parent process of each job writes this record |
| Neither | `lost`, or `suspect` if the computer went down |
| A group without an intent | Killed |

Jobs on helpers are not judged by this table. Their leases start anew when the main computer returns.

**Size.** The queue's state is saved as a snapshot from time to time, and replay starts there, so that recovery takes
less than 10 s with 1,000,000 queued items. Older entries are reduced to the intent and outcome of each completed
item. Entries carry checksums and a format version; a damaged last entry is cut off, kept in a file beside the journal, and
reported. When the reserved space is 80 %
full, no work is admitted and the human is told, which leaves room to record the jobs that run.

## 9. Helper computers

Other computers nearby can take over much of the work: old Mac minis, or machines with several times the memory of the
main computer. The design assumes up to about 8 helpers. That is a size to test with, not a limit in the code.

"Main" means the computer where the person sits, where the queue lives and where the main GPU is. It does not mean the
largest one.

### 9.1 Placement: helpers first

Work that fits on a helper goes there by default. The main computer stays free for the person, the agents and its GPU.

1. **Find where the item fits**, after each computer's own reserve. Memory usually decides. It does not add up: every
   item must fit in one computer.
2. **Prefer helpers, and among them the smallest that fits**, so that large helpers stay available for large items. A
   large helper with nothing large waiting takes small items too.
3. **Use the main computer** for work that needs its GPU, for `--exclusive` timing runs, for programs that cannot be
   moved, and when helpers would delay the result noticeably. Noticeably means, initially, that the whole batch or job
   would take more than twice as long. A slow helper is fine for one item among many.
4. **Do not wait for stragglers.** When only a few items of a batch remain on slow helpers, they are also started on a
   faster computer, and the first complete result counts.

Copying counts as part of the time. Shares count over all computers together, and the most precious project chooses its
place first.

An item may be larger than the main computer. If the only computer that can hold it is away, the item waits, and `wait`
and `status` say which computer it is waiting for.

### 9.2 How it works

- **The main computer owns the queue** and lends jobs to helpers. Helpers never talk to each other. Only restartable
  jobs are lent.
- **Each helper runs its own `batchlid`**, with its own caps and reserve. It stays protected when the connection drops.
- **SSH is the only connection**, always opened by the main computer. It runs one fixed command, `batchlid --stdio`, and
  everything else travels as messages inside that stream. Items and arguments are never part of an SSH command, because
  SSH passes commands to a shell. Helpers hold no key to the main computer. A key that may submit work can run any
  program on the helper, so helpers should hold nothing private.
- **A package** is a directory named by its hash, with the program and the files declared by `--input`. Only missing
  files are copied, and old packages are deleted when the helper's disk fills up.
- **Results** are copied back and checked by hash before the helper deletes them.

**When a helper goes silent.** Every 10 s the helper asks for a heartbeat, which renews a lease of 300 s on all jobs
of that helper. Each side uses its own clock. A heartbeat carries a number, and the helper counts the lease from the
moment it asked for that heartbeat, not from its arrival, so a delayed message cannot extend it.

| | Main computer | Helper |
|---|---|---|
| Within the lease | Waits, and counts the helper's memory as occupied | Continues |
| Lease over | Requeues the jobs, and lends nothing to this helper | Stops `batchli run` jobs, so that two never run at once. Items continue, because a second copy is harmless |
| Connected again | Cancels attempts that are no longer wanted, takes complete results | Reports its jobs, memory and results |

The main computer waits 60 s longer than the lease before it requeues a `batchli run` job. A `kill` for a silent helper
is delivered when it returns.

### 9.3 Different computers

- A helper reports its architecture, processor features, memory and disk. A program built for the main computer's own
  processor may fail elsewhere, so helpers need a portable build. A program can have one build per architecture.
- **Trial:** each program first runs one item on a new helper. If it fails there but works on the main computer, the
  program is marked as not movable, usually because of an undeclared input, and the agent is told. If both succeed, exit
  codes are compared, and numbers with a relative tolerance of 1e-6. Larger differences are reported once per program.
- Floating-point results can differ between processors. Generations are compared on items that ran on the same kind of
  computer, or after repeated items have shown that the results agree.
- Helpers may sleep when there is no work and be woken over the network. Idle old computers also use energy.

### 9.4 Later

Macs with Apple silicon, GPU work on helpers, and borrowing a computer that normally serves a local AI model are
described in [LATER.md](LATER.md).

## 10. The API

One interface for every client: command line, agents and visualizer. It is unprotected: no passwords, tokens or roles.
It is a Unix socket that only the user's account can open, not a network port, because web pages can often reach local
ports and `run` starts any command.

A message is one `key=value` per line and ends with a blank line. A newline inside a value is escaped.

```
run
request_id=7f3a
submitter=agent:42
project=precious
program=generate
arg=--seed
arg={}
items=/data/items.txt

```

```
batch=4812
state=queued
start_low=300
start_high=2400

```

| Verb | Effect |
|---|---|
| `run` | Add a job or a batch of items |
| `update` | Replace a program's binary |
| `stop` | Start no more items, save checkpoints and exit; results are kept and work can be continued |
| `resume` | Continue work that was stopped, held after a trial, expired, or marked as not movable |
| `kill` | End at once, do not restart |
| `move` | Move to the top of the project, or run next on the whole machine |
| `share` | Change a share for a limited time |
| `wait` | Block until work ends, a number of items is done or a time limit passes, then return a digest |
| `results` | Return partial results at once, as a short digest |
| `status`, `timeline` | Current work; past and planned work |
| `watch` | Current state, then every change |

**Retries are safe.** Every verb that changes something takes a `request_id`. A repeated id returns the first reply with
`duplicate=1`; the same id with other content is an error. Ids are remembered for 7 days. Without an id, `run` and
`rerun` with a program and items equal to those of the newest unfinished generation return that generation, and
`stop` and `kill` on ended work report its state.

**Versions.** Each connection, also to a helper, begins with the protocol version and the list of supported features.
Incompatible helpers get no work and are shown in `status`.

**Errors** carry a stable code, a retry hint and a corrected command where possible:

```
error=quota_items
retry=never
hint=Project has 1000000 queued items, the limit.

```

A refusal that protects someone else's work never suggests `--force`. It names the owner and a safe next step.

`retry` is `never`, `now` or a number of seconds. The causes in the digest are those of section 5.5.

**Waiting for something is always explained.** `status` and `wait` show `waiting_for=`: memory, disk, a reservation, a
trial, an exclusive run, or a named helper.

**Names.** Actions name an id, never a position in a list. The command line also accepts an experiment's name, which
means its newest generation in the current project, and prints the id it acted on. By name, `stop`, `kill` and `update`
refuse work of another submitter unless `--force` is given, since two agents in one repository may use the same program.

**Who did it.** Clients state `submitter=` and `by=` themselves: `batchli-view` says `human`, the agent hook says
`agent:<session>`, and the command line says `human` only at a terminal outside an agent session. This is a convention
for honest clients, not proof. After a human kill, `wait` returns `by=human` and the reason, so that the agent does not
submit the work again. `resume`, or submitting the same work again, is refused after a human `stop` or `kill`, until a
human allows it. `move` and `share` are meant for humans; every intervention is logged and shown.

**For agents.** `wait` has a time limit, because their tool calls do; at the limit it returns a partial digest. When the
service restarts, `wait` connects again and keeps its run and its time limit. After 60 s without the service it ends with
the exit code 69, which means that the state of the run is unknown, not that it failed. The
digest is short: it groups failures by cause, with one example and one log path for each group. It ends with `next=`,
one safe next step. News that concerns the agent, such as a failed trial or a killed command, appears once as `notice=`
in its next reply, because there is no other way to reach it. The commands agents use often, such as `wait` and
`results`, start in less than 0.01 s; the timeline is a separate program.

**Text from jobs is not trusted by terminals.** Control characters and escape sequences are shown escaped.

Permanent shares live only in the file. A client that reads too slowly is disconnected; the service never waits for it.

## 11. The visualizer

A programme guide from 1 day in the past to 3 days in the future.

- Each computer has a band, the main one on top, and each project is a channel within it. The height of a band is that
  whole computer.
- A block's thickness is its thread count, and it changes as the grant changes. Very thin blocks are gathered into one
  labelled block that can be opened. Idle cores are hatched, and so is memory that is granted but unused.
- Colour is the project, and a label shows the generation. A batch is one block that can be opened.
- Blocks fill as items complete, with speed and expected finish. Stalled jobs are highlighted.
- Memory, VRAM and disk have their own strips, with the grant as outline and the use as filling. A job with one thread
  and 60e9 bytes must not look harmless.
- The past shows failures, kills, checkpoints, reboots and human interventions. Each kind has its own symbol, and each
  project a label, so nothing depends on colour alone. Colour is off when `NO_COLOR` is set or the output is not a
  terminal; then `batchli timeline` prints `key=value` lines.
- The future fades with uncertainty, computed from several hundred simulated futures.
- **The picture is stable.** Planned blocks move only when the difference matters, not at every update.
- Old plans are kept, to compare planned with actual.

**Interventions:** stop, kill, move to top, run next, temporary share, and "give me my computer", which frees half the
machine for an hour. None bypasses the memory caps. Each is previewed first: a list of the jobs that would be delayed,
with their old and new expected finish, and their old places outlined on the timeline.

**Run next** exists: `batchli promote NAME`, or `p` in `batchli-top`. The latest promotion goes first, before all shares and
without patience, and what becomes free is kept for it as for a large job that has waited too long. It never exceeds
the pool, and only people may use it, because agents would promote everything.

**What-if:** shares and imaginary jobs can be changed in the page without touching the real queue.

**Connection:** a browser cannot open a Unix socket, so `batchli-relay` serves the page and relays messages. It listens
on the local machine only, uses a random token in its address, and rejects requests from other websites. It relays only
`status`, `timeline`, `watch`, `results`, `stop`, `resume`, `kill`, `move` and `share`. Verbs that can start a program
of the client's choosing, such as `run`, `rerun` and `update`, are never relayed.

**Terminal:** `batchli timeline` shows the same plan when the desktop is dead, and every intervention is also available
from the command line.

## 12. Testing

Up to about 30 % of the effort goes into tests and benchmarks. The numbers are starting targets, to be revised after the
first measurements.

| Test | What it does | Passes when |
|---|---|---|
| Survival | Jobs start a thread per hardware thread, allocate without limit, fill the disk, saturate its speed, fill the process table and `/dev/shm`, ignore `SIGTERM`, and leave children behind, while interactive use grows beyond the reserve and `systemd-oomd` is on | No agent session, desktop process or innocent job dies. In the desktop's group, memory stalls stay under 1 % of the time, and 99 % of wake-ups take less than 0.05 s |
| Containment | An unsubmitted command allocates without limit, starts background children, and tries to leave its group | Only that session's command dies, and only that session is told |
| Simplicity | An existing experiment becomes a `batchli run` with items | Its source is unchanged, and it still runs by hand |
| Service torture | `batchlid` is killed, and a power failure that loses unsaved writes is simulated, before and after every write to disk. The reserved space runs out | No job is lost, counted twice or left without a cap |
| Checkpoint torture | Jobs are killed at random moments and resumed | Deterministic jobs match an uninterrupted run bit for bit |
| Helpers | Helpers are disconnected, rebooted and filled up at random moments, for less and more than a lease | No item is lost or counted twice, and no `batchli run` job runs twice at once |

The survival and containment tests run in a virtual machine until they pass there, then on a real workstation, with the
hardware and kernel stated. The same load runs at least 20 times each on a stock system, with the systemd settings of
stage 0, and with Batchli. The survival rates of all three are published.

**Simulation:** thousands of days with bursts, crashes, vanishing helpers, floods of small jobs from one agent, and
misbehaving jobs, using heavy-tailed durations and arrivals with 1/f spectra. **Replay:** recorded days under different
rules. For this, `batchlid` logs every input that `batchli-core` receives: measurements, reports, requests and activity.
Feeding the log back must give the same decisions.

- Both compare with two simple policies: first come, first served, and the same with plain backfilling. Batchli must
  beat both in time to the first useful answer without wasting more work than the better one.
- **Is the simulator right?** A recorded day runs live on a test computer and in the simulator. The causes in the
  outcome table must agree, and start times must fall within the predicted ranges as often as these claim.
- Measures: time to the first useful answer, share accuracy, utilization, wasted work, prediction error, and waiting
  time as median, 99 % quantile and maximum, for each project, size and kind of submitter.
- Results are given with their spread over at least 20 seeds.
- One case must always hold: a large job of the precious project starts within the bound of section 6.3, however long
  the queue of small jobs from others.

Random numbers come from xoshiro256** seeded through splitmix64, wrapped in one place.

## 13. Stages

0. **Baseline.** Stock systemd settings only, by hand: a capped group for agents' commands, guaranteed memory for the
   desktop, agents in units of their own, jobs as first victims. A small script logs crashes, memory kills and idle
   cores. After some weeks we know how much is solved without any new program, and what Batchli must add to be worth it.
1. **Guardian.** First `batchli-contain` (5.4) and the reactions to pressure (5.6), which help before any experiment is
   changed. Then the service with its journal, hard caps, admission, two share levels, learned memory with retries, the
   results file, and `run`, `wait`, `status`, `logs`, `results` (counts and scores only), `stop`, `resume` and `kill`.
   Survival, containment, simplicity and service torture tests.
2. **Fast iteration.** `update` with trials, generations, comparisons between them in `results`, `--input`, checkpoints
   for long computations, reservations.
3. **Helpers.** Packages, SSH connection, leases, helpers-first placement, helper test. Linux helpers only.
4. **Visibility.** Terminal timeline, `move` and `share`, then `batchli-view` with interventions and what-if.
5. **Elasticity.** Control file, changing grants, `batchli-worker`, lending reserved cores, several GPU jobs at once.
6. **Learning.** Speed-up and memory curves, better predictions, and the predicted range in `results`.

[LATER.md](LATER.md) can follow stage 3 when a suitable Mac is at hand. `batchli-core` is pure from stage 1.

**Each stage must earn the next.** Before a stage begins, the log shows a loss that it would remove: crashed nights,
idle cores, waiting time, or tokens spent on waiting.

## 14. Open questions

Assumed here, not yet confirmed:

- Unsubmitted heavy commands are contained, not refused.
- Side projects keep their 10 % while the precious project runs large jobs, rather than waiting for it to finish.
- Installation as a system service, which needs administrator rights once.
- Agent sessions are not hosted by the service. A small separate tool starts each one in its own systemd unit, which
  keeps the scope clean. Until it exists, this can be done by hand.

To find out:

- Which existing experiment is converted first, for the simplicity test.
- **The statistics of `results`.** Which method gives a range that stays valid under repeated looks, counts unfinished
  and failed items as unknown, and is still narrow enough to be useful.
- Whether half of a submitter's part is right for its newest experiment (6.3).
- **Total progress of different programs** (6.4): how to add it up, and how to keep that control stable.
- Whether people read the timeline correctly. To be tested with a few users in stage 4.
- Whether the main computer should work first while nobody is there and helpers sleep, to save energy. For now, helpers
  come first.
- Whether a limit on the rate of submissions is needed as well as one on their number.
- Good starting values for the first memory cap, the contained group's budget and the disk reserve.
