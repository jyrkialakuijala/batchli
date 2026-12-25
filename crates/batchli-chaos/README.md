# Chaos: agents on one computer, with and without Batchli

A simulation of 5 to 20 agents that share a computer with 128 GiB of memory and 32 threads. They submit experiments
of all sizes, and also start builds, tests and other quick commands that no queue sees. Now and then their jobs
together need more memory than there is.

```
cargo run --release -p batchli-chaos                 # 20 seeds of 14 days: about a minute with two threads
cargo run --release -p batchli-chaos -- --help       # load, number of agents, how often a session goes down, ...
```

With Batchli, the real code of `batchli-core` decides what starts, with which cap, and what ends; only the jobs and the
clock are simulated. Without it, each agent runs its experiment like `xargs -P`. Both get the same agents with the same
experiments, in the same order, from the same seed.

## What is assumed

- **Sizes:** memory and duration are log-uniform (as many jobs in each octave): programs of 50 MiB to 32 GiB and 5 s to
  1 h, 1 to 300 items. Items of one program differ by about 30 %. One program in 300 has an item that allocates
  without limit. The agents' activity varies as 1/f noise.
- **Without Batchli,** an agent looks at the free memory, takes at most half of it, or room for one item, and guesses
  what an item needs. It does not see that jobs of others are still growing. Some agents do not look, and size their
  experiment for the whole computer.
- **When memory and swap are full,** the whole session goes down in 1 of 10 cases, and all agents and jobs with it.
  Otherwise the largest process ends together with the agent that started it. At night a crash waits until 7:00.
- **After a loss,** finished items are kept, and the agent looks first, knows the real need, runs half as many items
  and waits longer each time.
- **The same rules hold with Batchli,** although in reality the kernel would then end a job before anything else.

Not counted: what a lost agent knew, the slowdown when many more threads run than the computer has, and disk. The first
two favour the side without Batchli. The agents and their jobs are invented: the
differences between the scenarios say more than the absolute numbers.

## What came out

Medians of 20 seeds of 14 days, with the default settings:

| | Without, 1 in 20 does not look | Without, all look first | With Batchli |
|---|---|---|---|
| Session crashes per week | 2.0 | 1.5 | 0 |
| Agents lost per week | 52.5 | 37.0 | 0 |
| Useful work, % of the computer | 47.5 | 47.6 | 47.6 |
| Median turnaround of an experiment, s | 1315 | 1529 | 2012 |

Batchli removes the crashes, but experiments take longer. The simulation showed one reason: once a large job had waited
for 600 s, nothing else started until it fit. Now other jobs may start if they should end in time, or fit beside it. On
the same seeds this made the median turnaround 18 % shorter and the useful work 7 % larger; with 20 agents, 31 % and
12 %. The longest turnaround grew by 2 % and 11 %, less than it varies between seeds.

To compare two versions of the scheduler on the same seeds, run both with `--each`.

## Recorded jobs instead of invented ones

```
cargo run --release -p batchli-chaos -- --journal ~/.local/state/batchli/journal
```

schedules the jobs of a real journal anew, with the rules of this version. Submissions come when they came, and items
need what they needed, but starts and caps are decided again. On the first recorded half day, with 90 experiments that
can be compared, the change described above gave:

| | Recorded | Before | After |
|---|---|---|---|
| Mean wait for the first start, s | 68 | 108 | 58 |
| Longest wait for the first start, s | 1751 | 2501 | 1330 |
| Median turnaround, s | 542 | 511 | 476 |
| Mean turnaround, s | 928 | 1009 | 945 |

Most of the recorded time ran under the older rules. What the replay leaves out: agents that submit their next
experiment sooner when the last one ends sooner, and that a job needs its memory only later than at its start. Memory
used by other programs is taken from the statistics, and assumed to be 20 GiB where there are none, as in this table.

One day is one sample, and a small shift can make a large job just miss its turn. Below the table of the day itself, the
command therefore compares 20 (`--seeds`) replays with shifted submissions, with and without tentative starts.
