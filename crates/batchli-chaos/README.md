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
two favour the side without Batchli. None of this has been compared with a recorded day of a real computer: the
differences between the scenarios say more than the absolute numbers.

## What came out

Medians of 20 seeds of 14 days, with the default settings:

| | Without, 1 in 20 does not look | Without, all look first | With Batchli |
|---|---|---|---|
| Session crashes per week | 2.0 | 1.5 | 0 |
| Agents lost per week | 52.5 | 37.0 | 0 |
| Useful work, % of the computer | 47.5 | 47.6 | 44.9 |
| Median turnaround of an experiment, s | 1315 | 1529 | 2601 |
| The same with `--patience 1e9` | | | 1750 |

Batchli removes the crashes, but experiments take longer. Much of that comes from the setting `patience`: once a large
job has waited for 600 s, nothing else starts until it fits. Without this rule the longest turnaround grows from 90215 s
to 128558 s.
