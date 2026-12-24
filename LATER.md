# Later: Macs and borrowed computers

This extends section 9 of [DESIGN.md](DESIGN.md). It is kept apart because nothing in the first three stages depends on
it. The native way also changes rules in `batchli-core`: without hard caps, admission needs wider margins, and "killed
for measured memory" becomes a cause of its own. Order: Linux in a virtual machine on a Mac, then loans, then native
macOS for GPU work.

## 1. Macs

macOS has no equivalent of the kernel limits this design relies on. There are three ways to use a Mac:

| Way | Suits | Protection |
|---|---|---|
| Linux installed directly | Intel models | Full |
| Linux in a virtual machine of fixed memory size | Processor work on Apple silicon | Full inside it, and its size is a hard cap |
| `batchlid` running natively on macOS | GPU work on Apple silicon | Weaker: memory is measured and offenders are killed, with no hard cap |

- The native way is needed because programs that use Apple's GPU interface (Metal) run on macOS itself. They must be
  written for it: a CUDA program does not run there.
- The weaker protection is acceptable only on a helper that nobody works at. A crash there costs a restart and some
  repeated items, not a desktop full of agents. It runs one GPU job at a time, with a wide margin.
- Processor and GPU share one memory on Apple silicon. `vram` is then part of `memory` and must not be counted twice.
- The virtual machine and native work also share that memory, so the size of the virtual machine is subtracted from what
  native jobs may use.

## 2. Borrowing a computer from a local AI model

A large helper may normally serve a local AI model. While the model runs, that computer takes **no jobs at all**. For a
big job that fits nowhere else, Batchli may borrow the whole computer:

1. Wait until the model has been idle for `idle_time` without a break, initially 180 s. Check once more, then stop it. A
   model that is answering is never interrupted.
2. Check by measurement that its memory is free. If it is not, give up and start the model again.
3. Run the big job alone. Other big jobs that are waiting follow directly, so that the model is reloaded only once.
4. Start the model again and check that it answers.

```toml
[helpers.studio.resident]
stop = "..."              # commands written by the human
start = "..."
ready = "..."             # succeeds when the model answers
idle = "..."              # succeeds when no request is running or waiting
idle_time = 180           # seconds
loan_max = 28800          # seconds
between_loans_min = 14400 # seconds
```

- **One idle moment is not enough.** An agent pauses between requests while it runs tools, so the model must stay idle
  for a while. The idle check runs about once per second, and any request starts the wait again.
- **A busy model wins.** The big job stays in the queue, and `status` and `wait` say that it is waiting for the model to
  become idle. Only a human can force the loan.
- **A small gap remains.** A request that arrives just as the model stops will fail, so clients must be able to retry.
- **Batchli does not manage the model.** It only runs these commands, so it remains a manager of work that ends.
- **The model always comes back.** The helper itself records the loan on disk and restores the model after a failure, a
  reboot or the end of the loan, without waiting for the main computer.
- **A lost connection does not end a loan.** The helper keeps the end time and enforces it on its own clock. The job
  continues until then, even beyond its lease, and the main computer does not requeue it before the loan has ended.
- **If the model does not come back**, the helper tries `start` three times, then marks itself as needing a human, shows
  this in `status` and on the timeline, and sends one notification. It takes no jobs in that state.
- **A loan has a limit**, which covers all jobs in it together. A job starts only if a cautious prediction of its time
  fits in what is left of the loan, or if a human consents. Otherwise the model returns, and the job waits. At the
  limit, a job that can save a checkpoint does so and continues in a later loan; any other is stopped.
- **Agents that use the local model do not submit computations.** Agents that use a cloud model do. The agent that waits
  for a big job therefore never loses its own model to that job. This is a convention: agents on the local model are
  simply not told about `batchli`, and heavy commands they start anyway are contained (DESIGN.md, 5.4).
- **Agents on the local model pause during a loan.** Their sessions stay, and they continue when the model is back.
- **Jobs do not call the local model.** If that is ever wanted, they must be able to declare it, so that a loan and such
  a job never overlap.
- The time to stop and reload the model counts as part of the cost of the job.
- An ordinary big program runs in a Linux virtual machine that is started for the loan with most of the memory. A
  program for Apple's GPU needs the native way (section 1).
- Loans are shown on the timeline, planned ones too. A human can refuse one, or end one early.

## 3. Tests

- **Loan test:** interrupt every step of a loan, including by a power loss, a lost connection and a model that never
  becomes ready. The model always comes back, or a human is told once. No loan lasts longer than `loan_max`.
- **Two waiting jobs** of 25000 s and 20000 s that cannot save checkpoints: the second does not start in the same
  loan of 28800 s.

## 4. Open question

- Whether big jobs on a large Mac need its GPU. If so, native macOS helpers come before loans.
