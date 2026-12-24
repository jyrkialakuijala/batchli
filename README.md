# Batchli

Batchli will run the computations of people and AI agents on one Linux workstation and a few helper computers, without
letting them take the workstation down.

> **Status: design only.** The program does not exist yet, and the commands below show how it is meant to work. What
> can be used today is [baseline/](baseline/README.md): protection with stock systemd settings and two small scripts.

The name follows Brotli, Zopfli, Guetzli, Butteraugli and Jpegli: the Swiss German ending makes it "a little batch".

## The idea

An experiment is an ordinary program that handles one item and exits:

```
batchli map --items items.txt -- ./generate --seed {}
```

Batchli runs as many items at once as the computers can carry, and collects the results in one table. The program needs
no library, and still runs by hand.

- **The computer survives.** Every job has a memory cap enforced by the kernel, and all caps together fit in memory.
- **The newest question comes first.** Old experiments fade when a better idea arrives.
- **The most precious project gets most of the machine.** Small jobs of others fill the gaps.
- **Helpers first.** Work that fits on another computer goes there, so that the workstation stays free.
- **Agents wait cheaply.** They get short digests, can look at partial results, and can stop an experiment early.
- **You stay in charge.** A timeline shows the past day and the next three, and lets you stop or promote work.

## A typical session, as planned

```
batchli map --items items.txt -- ./generate --seed {}   # start an experiment
batchli wait generate --done 50                         # return when 50 items are finished
batchli peek generate                                   # look at the results so far
batchli update --rerun generate target/release/generate # compare a new version on the same items
batchli stop generate --reason "no longer relevant"     # stop, and keep the results
batchli resume generate                                 # continue after all
```

## Documents

| Document | Read it for |
|---|---|
| [INTRODUCTION.md](INTRODUCTION.md) | Why this exists, what it is not, and what makes it hard |
| [DESIGN.md](DESIGN.md) | How it will work, what exists already, the order of building it, and the open questions |
| [LATER.md](LATER.md) | Macs, and borrowing a computer from a local AI model |
| Reviews [1](docs/review-2026-12-24-disposition.md) and [2](docs/review-2026-12-24-b-disposition.md) | What 25 and 30 expert viewpoints found, and what was done about it |

## Plan

0. **Baseline:** stock systemd settings by hand, to learn how much they already solve
1. **Guardian:** the service, memory caps, project shares, and the basic commands
2. **Fast iteration:** replacing programs, comparing versions, checkpoints
3. **Helpers:** other computers, over SSH
4. **Visibility:** the timeline, in the terminal and in the browser
5. **Elasticity:** jobs that grow and shrink while they run
6. **Learning:** better predictions of time, memory and results

## Taking part

The most useful contribution now is criticism of the design, above all of its open questions (section 14 of
[DESIGN.md](DESIGN.md)).

## Licence

Apache 2.0, see [LICENSE](LICENSE).
