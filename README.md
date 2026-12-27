# Batchli

Batchli will run the computations of people and AI agents on one Linux workstation and a few helper computers, without
letting them take the workstation down.

> **Status: early code, in first real use.** The first version of the service and its commands passes its unit tests and
> has run about a hundred real experiments. Helpers do not exist yet. A
> page in the browser and `batchli-top` in a terminal show allocations and progress, without planned work. Protection with stock systemd settings and two small scripts is in [baseline/](baseline/README.md).

The name means a small batch processing system: *-li* is a Swiss German diminutive.

## The idea

An experiment is an ordinary program that handles one item and exits:

```
batchli run --name generate ./generate --seed {} :::: items.txt
```

Batchli runs as many items at once as the computers can carry, and collects the results in one table. The program needs
no library, and still runs by hand.

- **The computer survives.** Every job has a memory cap enforced by the kernel, and so have all jobs together.
- **The newest question comes first.** Old experiments fade when a better idea arrives.
- **The most precious project gets most of the machine.** Small jobs of others fill the gaps.
- **Helpers first.** Work that fits on another computer goes there, so that the workstation stays free.
- **Agents wait cheaply.** They get short digests, can look at partial results, and can stop an experiment early.
- **You stay in charge.** A timeline shows the past day and the next three, and lets you stop or promote work.

## A typical session, as planned

```
batchli run --name generate ./generate --seed {} :::: items.txt   # start an experiment
batchli wait generate --count 50                                  # return when 50 items are finished
batchli results generate                                          # look at the results so far
batchli rerun generate --program target/release/generate          # compare a new version on the same items
batchli stop generate --reason "no longer relevant"               # stop, and keep the results
batchli resume generate                                           # continue after all
```

## An example day's workload

This is what one workstation really ran in 15 hours of 25 December 2026. It has 32 threads and 121 GiB of memory, of which
jobs may use 29 threads and 80 GiB. Nine AI agents worked on three projects and submitted 108
experiments. In 95 of them jobs had ended by then, 1754 in all, which took 165 hours of processor time:

| Kind of experiment | Experiments | Jobs | Typical job | Memory of a job | Processor time |
|---|---:|---:|---|---|---:|
| Quick sweeps, such as one test for each input | 29 | 1129 | 22 s | 0.06 GiB, at most 2.8 | 5 % |
| Sweeps of minutes, such as comparing parameters | 27 | 301 | 195 s | 0.6 GiB, at most 2.2 | 15 % |
| Long sweeps, such as simulations and calibrations | 25 | 310 | 1000 s | 1.1 GiB, at most 6.5 | 57 % |
| Large single jobs, such as running a big model | 8 | 8 | 54 s to 3 hours | 16 to 51 GiB, 8 to 16 threads | 24 % |
| Other single commands | 6 | 6 | 186 s | at most 1.2 GiB | 0.2 % |

The typical job is the median. The examples show what such work can be, not what each experiment did. Work came in waves,
and a few large jobs filled the afternoon:

```
Hour    New   Jobs   Threads busy, of 29
03       14      6   █████                 5
04        6      7   ███████               7
05–07     0      0                         0
08        4      6   █████                 5
09       13     16   ████████████████      16
10       18     17   ████████████████      16
11       10     15   ██████████████        14
12       15     21   ███████████████████   19
13        3      8   ████████              8
14       13      8   █████████████████     17
15        4      7   ███████████████████   19
16        3     12   █████████████████████ 21
17        5      8   ████████████████      16
```

"New" counts the submitted experiments, and "Jobs" the mean number of jobs at once. Jobs that still ran at the end are
not counted, so the last hours were busier than shown.

- **Most work started at once.** Of the 78 experiments that did not wait for another one on purpose, 55 started within 2 s.
  One in ten waited longer than 265 s, and the longest wait was 1751 s, of a job that asked for 40 GiB.
- **Caps ended 36 jobs.** 35 of these items finished later, with a larger cap. The lost attempts had run for 6.5 hours
  together, the largest loss of the day.
- **Another 75 jobs failed by themselves,** and people or agents stopped 14.
- **Memory was granted but not used.** This is why jobs may now start tentatively. In 40 replays of the first 13.5 hours,
  the median of the mean wait for the first start fell from 102 s to 22 s.

A day like this can be replayed under other rules, see [Statistics](#statistics-for-making-it-better).

## Install

No administrator rights are needed. Building needs Rust 1.82 or newer. Every setting in `service/config.example` is optional.

```
cargo build --release
install -m755 target/release/{batchli,batchlid,batchli-top} ~/.local/bin/
mkdir -p ~/.config/batchli ~/.config/systemd/user
cp service/batchlid.service service/batchlid-failed.service service/batchli.slice ~/.config/systemd/user/
cp --update=none service/config.example ~/.config/batchli/config
loginctl enable-linger                               # start at boot, not at login
systemctl --user daemon-reload
systemctl --user enable --now batchlid.service       # after an update or new settings: batchlid check && systemctl --user restart batchlid
```

To watch the queue, run `batchli-top` in a terminal: memory, threads, progress, what waits and why, and what has ended.
It takes about 5 MiB of memory and 0.2 % of one thread, so it can stay open. `batchli-top --once` prints the picture
once.

The arrows choose an experiment, and a key acts on it: `p` runs it next, `s` stops it, `r` resumes it, `x` kills it for
good, and `f` repeats its failed items. Stop and kill ask first. An experiment that was promoted with `p` (or
`batchli promote NAME`, for people only) goes before all others, but it still waits until its memory is free, so that
no running job is put at risk.

![batchli-top in a terminal: bars for memory and threads, the progress of each experiment, and what has ended](docs/batchli-top.svg)

The page in a browser takes no memory until it is opened, and ends itself 5 minutes after it is closed. It also has a chart over time and the items of each run. It needs Python, and Rust with the
target `wasm32-unknown-unknown`:

```
crates/batchli-view/build                            # or: RUST_WASM=/path/of/another/rust crates/batchli-view/build
mkdir -p ~/.local/share/batchli-relay
cp -r crates/batchli-view/{batchli-relay,page} ~/.local/share/batchli-relay/
ln -sf ~/.local/share/batchli-relay/batchli-relay ~/.local/bin/
cp service/batchli-relay.{service,socket} ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now batchli-relay.socket
batchli-relay link                                   # prints the address, which works on this computer only
```

## An AI model with a queue of its own

A local AI model serves only a few queries at once, and stands idle in between. Batchli can be the gate before it:

```
# in ~/.config/batchli/config
ai_server=http://192.168.1.20:9931    # the model, such as llama-server on another computer
ai_queries=8                          # how many queries it gets at once
ai_context=131072                     # how many tokens of context they may have together
```

Then give agent programs the address `http://127.0.0.1:9931` (or that of `ai_listen=`) instead of the model's. In the Pi
harness that is `/login llama.cpp`. Everything else stays as it is, also the key, which only passes through.

People and agents run such programs themselves, with all they can do. An agent can lead sub-experts, continue and fork their
sessions, and see every step: [CLIENT.md](CLIENT.md) has examples. Batchli limits only the queries:

- **A session takes room only while the model answers it**, not while it thinks what to ask, runs a tool or waits for you.
- **A query waits when there are too many, or too much context together.** It counts with its own length and the longest answer
  that it allows (`max_tokens`), or with everything if it sets no limit. Its length in tokens is estimated from its bytes, and
  the estimate learns from the numbers that the model reports.
- **Everybody gets a turn.** Turns go around between the runs of the queue and those who ask directly, so a review with
  a hundred questions does not hold up a single one. People go first, but while agents wait, not twice in a row. Who asks is seen from the process at the other end.
- **Who waits gets a sign of life** every 15 seconds, also while the model reads a long query, if the answer is a stream.
  Otherwise programs would give up.

This queue and the one for computations do not wait for each other. `batchli status` and `batchli-top` show the queries,
or why there is no gate, for example because another program has its port.
If the model falls silent in the middle of a query, the gate asks its server for `/health` every 30 s. After three questions without
an answer the query fails and the next one gets its turn. A server that never answers questions during a query gets an hour,
but it must answer one before the query, so a server that hangs already is noticed within 30 s.

A restart of the service cuts the answers that are on their way; agent programs usually ask again.

`ai/batchli-review FOLDER` puts a review of a project with [Lenses](https://github.com/jyrkialakuijala/lenses) into the
queue, on this model. Several of them in the queue keep the model busy.

Find out how much the model really serves at once: with too high numbers, the queries wait there instead, where nobody gets a
turn. For `llama-server` it is the number after `--parallel`. The safest is a fixed part of its context for each, with
`--no-kv-unified` and `--ctx-size` for all together: then a query that grows too long ends only itself, and `ai_context` is not
needed. If they share one context and it is full, all of them may fail. `ai_context` prevents that only as far as its estimates
are right and nobody goes around the gate.

## Compiling on another computer

`remote/remote-cargo build --release` compiles a Rust project on another Ubuntu computer over SSH and copies the programs
back. It is a separate script, and only its first call, which prepares the other computer, may ask for a password. See
[remote/](remote/README.md).

## When memory runs out

A shortage of memory should end jobs, not the queue:

- **Every job has its own cap, and no swap.** The kernel ends only the job that exceeds its cap. If the job may be
  restarted, it returns to the queue with a larger cap.
- **A job that needs more gets more while it runs,** if there is memory. A little below its cap the kernel slows it down,
  which leaves the service seconds to raise the cap, even if eight threads take memory at full speed. The new part comes
  from the pool, or is lent like the memory of tentative jobs. Without free memory the job goes on to its old cap. In
  20 replays of the first two and a half recorded days, this cut the work lost to kills for memory from 73000 s to 440 s. The replay
  assumes that the kernel always holds a job in time. `raise_caps=0` in the settings turns it off.
- **Unused memory is lent.** Most jobs need less than their cap, so further ones may start *tentatively* in what the others
  do not use, and even use more than `pool_memory`, while `least_free_memory` (10 % of the computer) stays free. A thread
  of its own watches this up to 200 times each second and ends the youngest tentative jobs first, long before memory runs out.
  They return to the queue and then wait for a place of their own. Only items that can be repeated and are not known to
  take more than an hour start this way. `tentative=0` in the settings turns it off.
- **All jobs together have a cap**, and the guaranteed ones fit in `pool_memory`. Only lent memory may exceed it, up to
  what leaves `least_free_memory`. The kernel enforces this, and the service runs outside their group.
- **The service watches the free memory.** No job starts unless `reserve_memory` stays free. Below 4 % of the
  computer's memory (or half of `least_free_memory`, if that is less), it ends restartable jobs one at a time and puts them
  back in the queue.
- **If the kernel must choose, it takes jobs first.** Their `OOMScoreAdjust` is 500, or 1000 if they are tentative, and that of the service is 100, the
  lowest value possible without administrator rights. While no jobs run, a program outside Batchli with the value 0 is
  chosen before the service only if it uses more than about 10 % of memory and swap.
- **Jobs outlive the service.** If it ends, they go on; systemd starts it again, and it reads the queue from its journal
  and takes over the running jobs. The same happens if its main loop hangs for 5 minutes.
- **The journal has a copy,** `journal.copy` beside it, made at each start and once an hour, after every line of the
  journal was checked. If a part that was copied is damaged later, `batchlid repair` puts it right and keeps all newer
  events. A message on the desktop tells you if the check finds damage. The copy is on the same disk.

After 5 starts within 10 minutes systemd gives up. Running jobs then still finish, but no new ones start until you
start the service by hand. A message on the desktop tells you.

```
batchlid check                                       # are the settings and the journal good?
systemctl --user status batchlid                     # is it running, and if not, why
systemctl --user reset-failed batchlid               # clear the count of failures
systemctl --user start batchlid
```

## Statistics for making it better

The service notes once a minute how busy the computer was and which experiments waited for what, how each job used its
memory over time, and which commands were refused. This stays on the computer, in `statistics` beside the journal, in at
most two files of about 16 MiB.

```
batchli statistics --days 7                          # waits, unused memory, wrong predictions, lost work, mistakes
cargo run --release -p batchli-chaos -- --journal ~/.local/state/batchli/journal   # the same jobs under changed rules
```

## Can an agent find out why a run failed?

`bench/debugging/play.py` asks agents this about small invented programs, with and without the page
[CLIENT.md](CLIENT.md). In the recorded 36 answers to three hard questions, by three models, all 18 with the page were
right, and 17 of 18 without it. With the page they read a median of 3.6 kB of output, without it 6.4 kB. This is a small
sample, it compares Batchli with no other tool, and one of the three programs was made harder afterwards.

## Documents

| Document | Read it for |
|---|---|
| [CLIENT.md](CLIENT.md) | The commands, on one page, for agents and people |
| [INTRODUCTION.md](INTRODUCTION.md) | Why this exists, what it is not, and what makes it hard |
| [DESIGN.md](DESIGN.md) | How it will work, what exists already, the order of building it, and the open questions |
| [LATER.md](LATER.md) | Macs, and borrowing a computer from a local AI model |
| Reviews [1](docs/review-2026-12-24-disposition.md), [2](docs/review-2026-12-24-b-disposition.md) and [3](docs/review-2026-12-27-disposition.md) | What 25, 30 and 25 expert viewpoints found, the last ones in the code, and what was done about it |

## Plan

0. **Baseline:** stock systemd settings by hand, to learn how much they already solve
1. **Guardian:** the service, memory caps, project shares, and the basic commands
2. **Fast iteration:** replacing programs, comparing versions, checkpoints
3. **Helpers:** other computers, over SSH
4. **Visibility:** the timeline, in the terminal and in the browser
5. **Elasticity:** jobs that grow and shrink while they run
6. **Learning:** better predictions of time, memory and results

## Reviewed with Lenses

The design was reviewed twice with [Lenses](https://github.com/jyrkialakuijala/lenses), which looks at a project through
many narrow expert viewpoints and turns what they find into a prioritized list of work. Before the first line of code,
25 and then 30 viewpoints reported 195 findings, which came down to 117 problems. What was done about each is in the
[first](docs/review-2026-12-24-disposition.md) and [second](docs/review-2026-12-24-b-disposition.md) disposition.
A third review read the code: 40 problems, in the [third](docs/review-2026-12-27-disposition.md) disposition.

## Taking part

The most useful contribution now is criticism of the design, above all of its open questions (section 14 of
[DESIGN.md](DESIGN.md)).

## Licence

Apache 2.0, see [LICENSE](LICENSE).
