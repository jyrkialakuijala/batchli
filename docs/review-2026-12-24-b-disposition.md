# Disposition of the second review of 2026-12-24

The project was called Batch at the time of this review. It is now Batchli, and its commands and
files are named after it.

30 expert viewpoints, 20 of them generated from the complete INTRODUCTION.md, reviewed the documents of commit
`5132446` with the tool Lenses. One language model played all of them and also checked the findings. They reported 103
findings, merged into 60 problems. The meaning of **fixed**, **refuted** and **banked** is as in the
[first review](review-2026-12-24-disposition.md); a fix is a written rule, not a tested one.

Totals: 56 fixed, 1 refuted, 3 banked. Numbers refer to sections of DESIGN.md unless another document is named.

## Fixed

| Id | Finding | Fix |
|---|---|---|
| Ta44c9963 | `lost` jobs are requeued without limit, so a workload that crashes the machine is relaunched after every reboot | 5.5: cause `suspect`. One lone retry after the computer went down, then a human decides. |
| Tfc648a11 | Checkpoint is stored per attempt (and per computer), so a requeued attempt has no defined way to resume from it | 2.6: `state` belongs to the item. Helpers copy checkpoints back. |
| T68029d46 | `--exclusive` lets any project, even one with a 10 % share, freeze the whole main computer with no charge and no cap | 6.5: the project is charged for the whole computer; more than 600 s needs a human. |
| T779fde84 | After the main computer restarts, the recovery rule marks helper attempts 'lost' at once, bypassing the lease, so a batch run job can run twice at the same time | 8.1: the recovery table covers only the main computer's jobs; leases of helpers start anew. |
| T3beb567a | Pressure relief by 'stop' waits up to the 30 s SIGTERM grace, so the response 'within about 1 s' does not free memory within 1 s | 5.5 and 5.6: no grace period under memory pressure. |
| Tca8ea9f8 | Contained group of agent shell commands has a memory cap but no CPU limit, so the reserved interactive cores are not protected | 5.4: the contained group is limited in cores, weight, processes and visible threads. |
| T374bdbd6 | An agent can undo a human's stop with `resume`, and nothing blocks it from resubmitting work a human killed | 10: after a human `stop` or `kill`, `resume` and resubmission are refused until a human allows them. |
| Tfaa4b303 | A job that obeys stop=1 has no defined exit status, so the outcome table can record a stopped item as complete | 4.2: exit with 75. 5.5: the service's own reason counts, whatever the exit code. |
| Tf3ce9676 | The crash protection, which is what a customer would pay for, can be built in an afternoon from systemd settings, and the design never measures Batch against that baseline | Stage 0 in 13, a row in the comparison of section 1, and a three-way survival test in 12. |
| Tf1f821a8 | Comparing versions on shared finished items is biased for good: superseded old-generation items are dropped, and failures are excluded from better/worse | 5.5 and 6.6: interrupted old items stay in their queue; one-sided failures are counted separately. |
| Tac385f81 | Splitting the project share between experiments does not stop one agent's stream of new experiments from starving others | 6.3: the share is divided between submitters first. |
| T0e52c042 | The journal protocol never says when entries reach disk or how they are ordered against publishing output | 8.1: what must be on disk before the next step. |
| Td07f446d | The rule for which job to stop is spread over five sections, and they give different orders | 5.7: one order for stopping jobs. Other sections refer to it. |
| Tc716d502 | @batch result-line grammar leaves values, numbers and violations unspecified | 4.1: syntax of values and numbers, and what happens to a bad line. |
| Tdee7849a | Memory caps have no stated exceedance target, and the named estimator (leaky integrators) tracks a mean rather than an upper quantile | 6.8: the first cap aims at fewer than 1 % of items reaching it, from maxima and not averages. |
| T7b69f3a5 | `batch update NAME` acts on all queued work of a program in 7.1 but on an experiment's newest generation in 10 | 7.1: `update` acts on the named experiment. |
| T69ed10ee | The disk guard stops the fastest writer as a failure, ignoring the rule to stop the job that loses the least work | 5.1 and 5.5: freeze first, then delete what may be deleted, then stop; one requeue. The fastest writer still goes first, because it is the cause. |
| Tc9242ce1 | The retreat path for cores lent at night is unspecified for batch map items and for how activity is detected | 6.2: the login manager's idle state, and cores taken back within 1 s by narrowing them. |
| T1f39cced | An error's 'corrected command' would tell a literal agent to add `--force`, which defeats the refusals that protect other agents' work and `--keep` work | 10: a refusal that protects others' work never suggests `--force`. |
| T785deb3c | Pressure reaction and item admission form an unanalysed loop with no hysteresis; map items can flap between started and stopped | 5.6: nothing starts for 60 s, and the reserve shrinks back slowly. |
| Tb5566f6d | The helper renews its lease when a heartbeat arrives, so a delayed heartbeat can let a `batch run` job run twice at once | 9.2: the helper counts its lease from the moment it asked. |
| Td1bc2d88 | 'Batch' and 'Generation' name the same thing, with two different storage paths for its results file | Glossary: a batch id names a generation. One path for results. |
| T59b4530e | Single-number `start_estimate` and `time_left` hide the uncertainty of learned demand that section 6.8 says is an interval | 10 and 6.7: ranges instead of single estimates. 6.8: `estimate=none` without history. |
| T037aa529 | The journal and results are kept forever in space reserved in advance, but nothing says what happens when that space runs out | 8.1: at 80 % of the reserved space, no work is admitted. |
| T4e8db7a1 | Commands that an agent starts through tmux, screen or systemd-run --user leave the contained group and land in the uncapped desktop or agent group | 5.4: a table of ways to escape, with an answer to each. |
| T75bc17e0 | The fallback that puts a command directly into the contained group cannot work for an unprivileged wrapper, so agent shells are cut off whenever batchd is down | 5.4: the fallback now uses the user's own systemd manager. The finding was right: the old one could not work. |
| T1d6e72ab | Survival test is one pass/fail run in a VM, with no uncontrolled baseline, no repetition count and no stated hardware | 12: at least 20 runs each on a stock system, with stage 0 and with Batch, also on real hardware. |
| T9fe1af8f | Recovery after a service crash: jobs still running, or finished while the service was down, are treated as `lost` | 8.1: running jobs are adopted, and a tiny parent process records how a job ended. |
| T5c6a747a | The documents disagree on whether the terminal timeline is part of the `batch` client or a separate program | 3: `batch-timeline` is a program of its own. |
| T18711444 | Paleness encodes both 'older generation' and 'uncertain future', so a pale planned block is ambiguous | 11: a label shows the generation; fading means only uncertainty. |
| Ta7b601b9 | 'Fails alone … even if every job goes wrong at once' is stronger than the design's own stated limits (GPU memory, escaping daemons, reserve overrun) | INTRODUCTION.md promises survival of memory failures only. 5.6 names what is not covered. |
| T96b17c2a | Result rows leave out the attempt's cap and command arguments, and the journal that holds them is only 'compacted', with no definition | 2.5: arguments, cap and cores are in every row. 8.1: what compaction keeps. |
| Te295a043 | Learned memory need excludes file cache, so it can only come from polling, and no sampling rate is stated | 6.8: sampled every second, with its error stated and an upper bound from the kernel. |
| T4af44a03 | The key for learned history is unspecified across binary versions and arguments, and the 60 s trial release can spread a version's memory regression over a whole batch | 6.8: what history belongs to, and how a new version inherits it. 7.1: the trial lasts as long as a usual item. |
| Tae3266f1 | No version negotiation in the helper stream, the client API or the control file | 10: version and features at the start of each connection. |
| T02e880c5 | The design says agents are 'told' and 'get one message', but defines no channel and no next-action field | 10: `notice=` and `next=` in replies. |
| Tc8eb299b | Service torture test kills the process only at the five job-start steps; journal durability and other persistence points get no fault injection | 12: simulated power failures around every write. |
| T7bc1e8c3 | Disk I/O protection is conditional on io.weight support, which the default scheduler on NVMe ignores, and the survival test does not saturate disk bandwidth | 5.1: `io.cost`, or a fixed limit. 5.6 watches disk pressure. The survival test saturates the disk. |
| Tb1b83258 | GPU memory: contained commands and the desktop share the GPU with the one scheduled GPU job, with no VRAM reserve or accounting | 5.1: graphics memory is measured for all processes, with a reserve for the desktop. |
| T2683c230 | No snapshot, recovery-time bound or format version for an append-only journal that is the only truth | 8.1: snapshots, a recovery time and a format version. |
| Ta9817069 | Storage root and journal location are undefined, and the peek example path contradicts the documented layout | 2.6: the root directory. 6.7: the example path matches it. |
| Tbc072457 | Learned estimates have no single owner: they are spread over retry policy, obedience score, admission and an outside learning job, with no defined interface | 3: one estimator in `batch-core`. |
| Td4edd8e6 | `batch-contain`, the stage-1 binary that every agent shell command passes through, is missing from the parts table | 3: `batch-contain` is in the table of parts. |
| T971f20b5 | Program binaries can be deleted under disk pressure while results that cite their hash are kept forever | 2.6: results do not keep programs alive, and a deletion is noted. |
| T51ae180a | Doubling the cap at most three times cuts off the memory tail, and the items lost are the large ones | 5.5: no fixed number of retries; the limit is what the project may use. |
| Tf8e9d171 | Helper trials report 'results differ' for ordinary floating-point differences, once per program and helper | 9.3: a relative tolerance of 1e-6, and one report per program. |
| Tbcc93b0b | Bit-for-bit determinism of batch-core across native and WebAssembly builds is not required, even though the same code runs in both | 3: the same decisions natively and in the browser, with a test. |
| T49f0dd85 | Simulation and replay claims have no failing thresholds, and nothing checks the simulator against the live daemon | 12: Batch must beat both simple policies, and the simulator is checked against a live day. |
| T424720a9 | An intervention preview does not say which blocks it delays or by how much, and the 'stable picture' rule can hide those delays | 11: a preview lists the delayed jobs with old and new finish. |
| T71f3602d | `batch-view` is listed as one part, but it is a WebAssembly page, a native window and a native HTTP relay server at once | 3: `batch-view` is the page, `batch-relay` the server. The native window is dropped. |
| Tc34840a6 | A native macOS backend needs more than a new kernel interface: the cap invariant, memory accounting and outcome table in batch-core change too | 3 and LATER.md: a computer states what it can enforce, and the claim is corrected. |
| Ta32d17d3 | No recorded input event log is defined, so 'Replay: recorded days under different rules' has no data source | 12: every input is logged; replaying it must give the same decisions. |
| Tf5c03e12 | No check of payback: the build plan has no baseline loss rate and no go/no-go gate, while a zero-code systemd fix may remove most of the motivating loss | 13: stage 0, and the rule that each stage must earn the next. |
| T5cbab86a | Helper keeps its own authoritative state (loans, lease enforcement), which contradicts 'one journal on the main computer is the only truth' | 8.1: helpers keep a small journal for leases and loans. |
| T93592b7e | Simulation runs batch-core only; the service's control loops in batchd (5.2, 5.3, 5.6, admission) are left out or must be rewritten for the simulator | 3: all decisions, including reactions to pressure, are in `batch-core`. |
| Tdb41233d | Thread count as block thickness in a whole-computer band makes small jobs and idle cores hard to see | 11: thin blocks are gathered; idle cores and unused memory are hatched. |

## Refuted

| Id | Finding | Why |
|---|---|---|
| Tc019dfcb | README links to LICENSE and docs/review-2026-12-24-disposition.md, which are not in the repository | Both files are in the repository. They had been left out of the files under review. |

## Banked

| Id | Finding | Why, and the next step |
|---|---|---|
| T5b19b636 | The rule that stops adding jobs when "total progress no longer rises" has no common unit across programs and no stability analysis | It needs a common unit of progress and an analysis of stability, and belongs to stage 6. Until then, only cores and memory limit the number of jobs (6.4). Next step: try relative speed as the unit in the simulation. |
| Tea6e11c9 | No usability or perception test of the visualizer is planned | There is no timeline to test yet. Next step: a test with a few users, and a check with simulated colour blindness, in stage 4. |
| T00bcfc72 | Helpers-first placement ignores energy cost and may wake idle helpers while the workstation sits idle | It goes against a decision of the owner: helpers come first, so that the workstation stays free. Next step: measure the energy per item once helpers exist, then ask again whether nights should differ. |
