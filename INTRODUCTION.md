# Introduction

You leave a few AI agents working overnight. Each starts some experiments, and each experiment assumes that it owns
every core of the computer. By midnight, twenty programs have become seven hundred threads. Memory runs out, the
desktop crashes, and the agents go down with it, along with everything they had worked out.

No single program did anything unusual. Nobody was looking after the whole. **Batchli looks after the whole.**
It is a small service for one Linux computer and a few helpers. People and agents hand it their work, and it decides
what runs, when, where, and with how many cores and how much memory.

## An experiment is just a program

```
batchli run --name generate ./generate --seed {} :::: items.txt
```

`generate` handles one item and exits. It needs no library, and it still runs by hand. Batchli does the rest: it runs as
many items at once as the machine can carry, skips the finished ones after a reboot, retries those that needed more
memory, and collects the results in one table. To report a result, the program prints a line: `@batchli score=0.913`.

## A job can fail, but it fails alone

Every job has a memory cap that the kernel enforces, and all the caps together fit in the machine. Even if every job
runs out of memory at once, the desktop and the agents keep running. Some cores and memory are always set aside for the
person at the keyboard. Work that fits on a helper goes there first, which leaves this computer and its GPU free.

## The newest question comes first

Most schedulers try to finish everything. But when you have a better idea, yesterday's experiment matters less, so
Batchli lets old work fade and starts on the new. Stopping early need not waste the work: items run in shuffled order,
the same for every version of a program, so two versions can be compared on the items both have finished. An agent can
peek at the results so far, and stop an experiment that has nothing new to tell.

You decide which project is most precious and give it, say, 90 % of the machine. Small jobs of others fill the gaps.

## You can see the plan, and overrule it

A timeline shows the past day and the next three, like a television guide: each project is a channel, and each block is
as thick as the cores it uses. You can stop a job, kill it or move it to the top, and see what that would delay before
you decide. When you kill a job, its agent is told why, so that it does not simply start it again.

## Seven things that make it work in practice

1. **Work outlives the desktop.** Batchli runs in the background from boot, and its queue survives crashes and reboots.
2. **Unsubmitted work is contained.** Heavy commands that agents start on their own share one capped space.
3. **Agents wait cheaply.** One call waits, then returns a short digest, so no tokens are spent on polling and logs.
4. **It learns.** Batchli remembers how much memory and time each program needs, so nobody has to declare it.
5. **Queued work stays current.** `batchli update` gives a new binary to all work that has not started yet.
6. **Long computations can resume.** A program that saves checkpoints is simply run again, and continues from the last.
7. **Jobs can breathe.** Willing programs adjust their threads and caches as they run, and use more cores at night.

## What Batchli is not

- **Not a cluster manager.** It serves one main computer and a few helpers, small or large, not a data centre.
- **Not a workflow engine.** Jobs do not depend on each other. If one step needs another, a script or an agent waits.
- **Not a security boundary.** It guards against accidents, not against hostile programs or users.
- **Not a scientist.** It collects results, but does not choose experiments, judge them or call AI models.
- **Not a host for servers.** It runs work that ends, not websites, databases or timed tasks.

It does one thing: it lets your computer work as hard as it can, all night, and still be there in the morning.

## The challenges

The idea is simple. These are the places where it can go wrong, and how we think about each.

### Memory cannot be taken back

A core can be given to another job in an instant. Memory cannot: it returns only when a program lets go of it, and a
program can claim gigabytes faster than any service can react. So the hard limit must be in place before a job starts,
and lowering it carelessly kills a job that was about to obey. This asymmetry shapes most of the design.

### A safe machine and a full machine are different goals

If the caps of all jobs must fit in memory together, the computer survives. But most jobs rarely reach their
caps, so memory stands idle. Tighter caps use the machine better and kill more jobs. Batchli chooses safety first, then
earns efficiency by learning what each program really needs.

### The future is hard to predict

Most jobs finish quickly, and a few run almost forever. For such jobs, the longer one has run, the longer it may still
need. A new version of a program can also behave unlike the old one. The timeline must therefore show honest
uncertainty, and the schedule must still be sensible when the predictions are wrong.

### Not all work asks for permission

Agents forget rules, and programs start other programs. Work handed to a container engine or a local model server runs
outside our limits altogether. A guardian that sees only the polite jobs protects nothing, so the rest must be
contained without getting in the way of ordinary commands.

### Other hardware plays by other rules

Linux can cap ordinary memory for any program. For graphics memory that depends on the driver, and macOS offers no such
cap at all. Helpers also differ in processor and speed, and may give slightly different results. We begin with one
graphics job at a time, and with a trial item on every new helper.

### Early answers can mislead

Quick items finish first, so early results favour whatever is quick. Looking again and again until one version seems
better will sooner or later crown a false winner. Batchli can show partial results within minutes, but it must also show
what is missing from them.

### Fresh work must not mean unfinished work

If the newest idea always wins, a restless week produces many beginnings and no conclusions. If old work is protected,
the new idea waits. Letting old work fade is our compromise, and only real use will show how fast it should fade.

### The guardian must not become the danger

A service that starts everything can also break everything. It must survive its own crash without losing a job, counting
one twice or leaving one without a limit. After a reboot, it must not repeat what brought the machine down.

### Agents are a new kind of user

They are fast, tireless and literal. They submit a killed job again, wait in expensive ways, and believe whatever a
message says. Every reply must be short, exact and clear about what to do next.

### Simplicity erodes

Each feature here is reasonable, and together they could bury the experiment under rules. Our test is strict: an
existing program must run under Batchli unchanged, and must still run without it. A feature that breaks this is wrong.

### Proving that it works

The failures that matter are rare, and testing them for real can crash the computer. So the scheduler is written to run
in simulation as well, through thousands of imagined days of bursts, crashes and misbehaving jobs.

## Status

The first code exists, but it is not ready for use. [DESIGN.md](DESIGN.md) describes how it will work and which questions are
still open. The licence is Apache 2.0.
