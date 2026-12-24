# Disposition of the review of 2026-12-24

The project was called Batch at the time of this review. It is now Batchli, and its commands and
files are named after it.

25 expert viewpoints, all played by one language model, reviewed the documents of commit `9278517` with the tool
Lenses. They reported 92 findings, merged into 57 problems. Each id appears exactly once below:

- **fixed**: the documents now answer it. No code exists, so a fix is a written rule, not a tested one.
- **refuted**: the claim does not hold.
- **banked**: true, but deferred, with the reason and the next step.

Totals: 55 fixed, 1 refuted in its main part, 1 banked. Numbers refer to sections of DESIGN.md unless another
document is named.

## Fixed

| Id | Finding | Fix |
|---|---|---|
| Tb868c80d | `stop` and `kill` never say how running processes end: no signal, no process-group/cgroup scope, no grace period | 5.5 defines stop and kill for every job: signals to the whole control group, 30 s of grace, then a kernel kill. |
| Tefa962f1 | Request-id idempotency exists only on the wire. The CLI agents actually use has no key, so a retried `batch run` can run twice | 10: `request_id` on every changing verb, kept 7 days. 2.3: repeating an active command attaches to it. |
| T19d3016b | No rule for telling a memory-cap kill from a crash, and no memory.oom.group, so a cap OOM can be classified as "any other error" | 5.1 uses `memory.oom.group`; 5.5 recognizes a memory kill by the group's own `oom_kill` count. |
| Td79070f6 | Backfill kills jobs that overrun the system's own learned runtime prediction, including non-restartable `batch run` jobs | 6.3: no job is stopped because our prediction was wrong. The reservation moves, and no more jobs enter the gap. |
| T9cd9ec47 | Survival arithmetic assumes interactive memory stays inside a reserve that nothing enforces | New section 5.6; the survival test lets interactive use grow beyond the reserve. |
| T610ac2e9 | No retention policy for results, outputs, logs, kept binaries, the on-disk queue or old plans | 2.6 has a retention table and the order of deletion. |
| Tb35cc482 | Large-job reservations apply only within a project, so lent memory can block a precious large job indefinitely | 6.3: reservations hold across projects. 6.1: how lent memory comes back. |
| T2c3457c3 | Default experiment name is the program name, so every `python3 script.py` run lands in one experiment named "python3", and nothing documented lets the user rename it | 2.2: interpreters give the script's name; `--experiment` sets another. |
| Tcc3c1de2 | Loan admission checks each job against loan_max, but chained jobs share one loan | LATER.md: the limit covers all jobs in a loan together, and each start is checked against what is left. |
| T53f10bce | `by=human` claims who did a kill, but the API cannot tell a human from an agent | 10: where `by=` comes from, and that it is a convention, not proof. |
| T1ee73350 | `stop` promises work 'can be continued later', but no verb or command continues it | New verb `resume` in 10 and 6.7, and in the README. |
| T6e24264e | Only `submit` is made retry-safe; a blindly retried `batch update --rerun` creates a duplicate generation, and name-based verbs re-resolve on retry | 10: rules for repeating every changing verb, including `update --rerun`. |
| T8f97a84f | Held, stopped and 'not movable' states have no documented command to recover them | `resume` leaves every held state; `waiting_for=` explains every wait. |
| Tcfebbb4d | Default experiment name lets two agents in one repository stop or supersede each other's work by accident | 10: by name, `stop`, `kill` and `update` refuse another submitter's work without `--force`. |
| T4b1a9344 | batch-view's browser relay blocks only `submit`, but `update` can also make the service run a binary of the client's choosing | 11: the relay has an allow list. `submit` and `update` are not on it. |
| T342c0da0 | Learned memory need and recorded peak memory will include page cache, so file-heavy jobs look as if they need their whole cap | 5.1 defines needed memory without file cache. Shared memory is included, which the finding's formula left out. |
| T7f571599 | Loan recovery has no plan for a model that fails its readiness check | LATER.md: three tries, then a visible state and one notification. |
| Tf5a9a9a6 | Disk budget has no enforcement mechanism, unlike memory; one job can fill the disk that holds the queue | 5.1: quotas where available, otherwise a check every second; space for the service is allocated in advance. |
| Ta4686094 | No comparison with existing tools (systemd-run, Slurm or HTCondor on one node, GNU parallel, Snakemake); novelty is not established | New comparison in section 1. Written from general knowledge; check it against current versions before relying on it. |
| T9ce31c10 | Loan on a helper: a dropped connection means both 'restore the model' and 'finish the items', and these cannot both happen | LATER.md: a lost connection does not end a loan; the helper enforces the end time itself. |
| T7b025924 | The simulation and replay measures leave out waiting-time tails, so starvation would not be caught | 12: waiting time as median, 99 % quantile and maximum, by project, size and submitter. |
| Td2764800 | No stable error codes, no retry hint and no closed vocabulary of failure causes in the API | 10: error codes with retry hints. 5.5: a closed list of causes. |
| Tb08ec291 | tmpfs and /dev/shm pages outlive the job's cgroup and break the "all caps fit in the pool" invariant | 5.1: private `/tmp` and `/dev/shm` for each job, and admission by measured free memory. |
| T0dc61fcb | No rule for reconciling a silent helper when it returns: stale copies keep running and main's view of its free memory is undefined | 9.2: leases, and what happens when a helper returns. |
| Tf853980e | The tests in §12 have no measurable pass criteria or baseline policies ("stays responsive", replay measures without targets) | 12: numeric targets, two baseline policies, spread over seeds. The numbers are first guesses. |
| Te4521b85 | The design does not give a commit order between the on-disk queue, control groups and published results, so crash recovery is left undefined | New section 8.1: the journal and the order of writing. |
| Tcdc6304e | Result rows and submissions carry no submitter, no time and no generation or attempt number | 2.5 lists submitter, times, generation, attempt and job. |
| Tfef6e36c | The rule for whether a stopped job runs again is written in several sections, and they disagree | 5.5 is the one table of outcomes. |
| T58ce4541 | `grant` means a limit in the glossary but a version counter in the control file, next to core counts | 4.1 and 4.2: the counter is now called `revision`. |
| T2003d9c4 | `{}` is a single unsplit argument, so a sweep over two or more parameters cannot be written without changing the program or adding a wrapper | 2.1: `{1}`, `{2}` for fields separated by tabs. A cross product is left to the script that writes the items. |
| Tb204b3a8 | Text from jobs and agents is shown in terminals and digests without any rule for control characters or escape sequences | 10: control characters are shown escaped. 4.1 restricts key names. |
| Tf2fb9016 | One `batchd` crate must cover the Linux cgroup main, Linux helpers and native macOS helpers, with no platform or role split | 3: one interface for everything that touches the kernel. Main and helper stay one program, because two would be more to install and keep in step. |
| T475506a2 | Rule "one result per item" has two commit points (output rename and results-file row), set by several duplicate-execution paths | 8.1: one journal entry completes an item. |
| Te7e0af0c | The 'no shell' promise for items does not cover the SSH hop to helpers, and ssh hands its command to the remote shell | 9.2: one fixed remote command; items never become part of an SSH command. |
| Tb8c41645 | No quota per agent or per project on queued jobs, items, results size or submission rate | 6.1 limits queued items per project; outputs already count against the disk budget. A limit on the submission rate is banked in section 14. |
| Ta046e880 | `batch run` behaviour depends on which signal the client gets, so a script or an agent timeout leaves the job running and a blind retry runs it twice | 2.3: only Ctrl-C at a terminal stops the job; it prints its id, and a repeated command attaches. |
| T33325d37 | The agent-containment wedge gets one vague paragraph, while helper loans and macOS paths get pages | 5.4 now specifies the wrapper, its failures and a test, and comes first in stage 1. Macs and loans moved to LATER.md. |
| T6e557605 | Desktop responsiveness rests only on static admission accounting: no PSI watch, no memory.low on the session, no OOM-victim ordering | 5.6: `memory.min`, a pressure watch, and jobs as first victims. |
| T94db92f3 | No restart policy, alert path or recovery message for when `batchd` itself fails to come back | 8: restart policy, one notification, what clients say. 8.1: recovery from a damaged journal. |
| Tfc0e4ba7 | Priority between different experiments in one project is undefined, so a stream of agent generations can starve other experiments' small batches | 6.3: the newest experiment gets half of the project's share, the others divide the rest. |
| T1e134144 | The contained group's 'a process in it dies' ignores systemd-oomd, which kills whole cgroups under memory pressure, and Batch has no outcome class for an oomd kill | 5.6: jobs and contained commands lie outside the session that `systemd-oomd` watches; the survival test has it on. |
| Td181a342 | The shared group for unsubmitted commands lets one agent's runaway command kill another agent's innocent command, and the wrong agent is told | 5.4: a group for each session, limited to half of the shared budget; the right session is told. |
| Te4f4afb8 | Jobs can reach the client socket and call `batch run` or `wait` from inside a job, so all slots can fill with jobs waiting on their own children | 2.3: jobs cannot submit jobs or wait for them. |
| T33e6dfdd | No naming or directory scheme for job outputs, logs, state and results, so nothing can be traced from a file back to its job | 2.6: storage layout and an `about` file. |
| T559ec546 | Young's checkpoint formula is applied to scheduler-initiated, state-dependent interruptions, outside its model | 7.2: the formula counts only unannounced failures, and its limit is stated. |
| T097a6bdc | No numbers for detecting a silent helper: no heartbeat interval or timeout formula, so detection time cannot be checked | 9.2: heartbeat 10 s, lease 300 s. |
| T49ca3f35 | Experiment, generation and batch are never tied together: one generation can hold several batches, yet commands act on 'the newest generation' and results are kept per batch | Glossary: a batch is the work of one generation, and added items join it. |
| T024bddd8 | 'Newest generation first' and the reserved start of a waiting large job have no defined precedence, so the large job can starve | 6.3: newer generations do not cancel a reservation. |
| Ta978a5b8 | The timeline encodes project, generation and failure state only through colour and shade, with no rule for shape, NO_COLOR or output that is not a terminal | 11: symbols and labels, `NO_COLOR`, and `key=value` output. |
| Ta67d6261 | Memory illustration in 6.4 fills the pool exactly only if the figures are hard caps; it does not say whether they are caps or grants | 6.4: the column is labelled as hard cap. 4.2: the control file holds grants. |
| T514a0f00 | No cold-start budget for the `batch` client or for the 5.4 hook that runs on every agent shell command | 5.4 and 10: less than 0.01 s for the wrapper and the frequent commands. |
| T3b3bea17 | No scale target for queued items or items per batch, and the whole-state interface of batch-core invites a rescan at every event | 3: targets of 1,000,000 queued items and 100,000 per batch, and a scheduler that works on batches. |
| Td092f61d | `@batch` result keys share one namespace with protocol keys and results-file columns | 2.5: the service's columns start with `batch_`, which programs may not use. |
| T9810e635 | No limit on @batch result lines or distinct keys; a buggy job can bloat the shared results table | 2.5: 64 keys per item; the last value and a thinned history are kept. |
| Tb94ef1a0 | Crash-loop recovery tightens caps while the retry rule doubles them and counts attempts, so the two rules work against each other | 8: after a crash, jobs return one at a time with their usual caps. 5.5: attempts the service ended do not count as memory retries. |

## Refuted

| Id | Finding | Why |
|---|---|---|
| T1bcfe0cf | The documents are undated and unversioned, and README links a LICENSE file that does not exist | `LICENSE` exists. It had been left out of the files under review. The smaller part was right and is fixed: DESIGN.md now has a revision and a date, and says that it decides where documents differ. |

## Banked

| Id | Finding | Why, and the next step |
|---|---|---|
| Tafb37dc0 | The method and coverage of peek's predicted range are unspecified, but the example draws a conclusion from it | Choosing the method needs experiments with simulated data, and the feature belongs to stage 6. Until then 6.7 marks its numbers as an illustration, and no range is shown. Next step: compare candidate methods in the simulation, measuring how often the range is right under repeated looks. |
