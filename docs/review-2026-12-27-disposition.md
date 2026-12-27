# Disposition of the review of 2026-12-27

This was the first review of the code. 25 expert viewpoints, played by several language models, read the repository with the
tool [Lenses](https://github.com/jyrkialakuijala/lenses). They reported 63 findings, merged into 40 problems. The meaning of
**fixed**, **refuted** and **banked** is as in the [first review](review-2026-12-24-disposition.md), but now a fix is code.

Totals: 38 fixed, 2 refuted, none banked as a whole. What is left of the fixed ones is at the end.

## Fixed: the service and its client

| Id | Finding | Fix |
|---|---|---|
| T696f7273 | Requests that are too large or too slow are reported as a version mismatch, and the service logs nothing | Each has its own problem and hint, and a line in the service's log. The client checks the size before it sends. |
| T2e9a6040 | `call_within` never enforces its timeout when `pidfd_open` is unavailable | Then the process is killed by its number, which stays reserved until it is waited for. This can also happen on a new kernel, with too many open files. |
| Tc9814258 | Two distinct items can share an attempt folder | A text that ends like a generated name, with `_` and 16 hexadecimal digits, gets a generated name too. No run stored on the author's computer had such an item. |
| Tbaf864e6 | An unreadable run directory is reported as already clean | Only a missing one is. Other errors are told. |
| T04e48035 | The recovery of a failing journal backup is never logged | "the journal is copied again", decided by a function with a test. |
| Tb610ed76 | The gate identifies a caller's socket by port numbers alone | Addresses and ports must match, also for IPv4 in a socket of IPv6. |
| T5427ca28 | A tool example can override the request's context reservation or streaming mode | A small reader of JSON (`json.rs`) returns only the fields of the outermost object. |
| T1c570d9f | Reservation tests bypass the request parser | A test through HTTP, with the limit in the query itself and in a tool. |
| T778b1ad4 | Valid JSON whitespace disables the signs of life in the queue | The same reader, and a test with a query that really waits. |
| Tf7f182e8 | Deleting a run puts its retained log and results in the cleaner's reach | The new contents are prepared beside the folder with hard links, then both are exchanged in one step (`RENAME_EXCHANGE`). The kept files never leave the folder. To move each item by itself would hold up the service in runs with many items. |
| T8bb5da1b | Deletion tests miss failures after retained files enter the trash | Tests that interrupt the deletion after each step, with the expected names written out. |
| T77091be2 | Ctrl-C may stop a newer generation than the one being followed | The request names the run. `tests/live ctrl_c` tests it in a pseudo-terminal. |
| T25b7447e | A continuously queued human group can starve an agent | While an agent waits, people do not go first twice in a row. |
| T79860459 | Hard-linked output can make disk pressure terminate the wrong job | A file with several names counts once. |
| Tb2f777af | A gate that failed to start looks idle in `batchli status` | `status` prints `ai_problem=` with the address and the reason, and `batchli-top` shows it. |
| Ta6b8317c | A failed cleanup can erase the marker needed to retry it | `order` goes last, and only when all else is gone. |
| Tab79914a | A truncated repetition count is credited as the full failure count | `logs` says "5242 times in the last 262144 bytes" when it shows only the end of a file. |
| T084c84fd | No declared minimum Rust version | `rust-version = "1.82"` in all crates, and in the README. |
| T48821942 | For shell builtins such as `cd`, the error suggests `./cd` | It says that this is a word of the shell, and to quote the line. |
| T9654a0ae | `--send` is checked and then dropped | CLIENT.md and the client say that it has no effect yet. |
| Teebf9850 | The nested-job refusal test accepts unrelated failures | The live test checks the reason, for `run`, `wait` and `rerun`, with a socket that nobody serves. |
| Te5f97218 | `batchli result --score 0.91` gets a hint about reading results | The hint is `batchli report score=0.91`. |

## Fixed: compiling on another computer

| Id | Finding | Fix |
|---|---|---|
| T1f5a0fa4 | Symlinks bypass the file filter and the `--also` check | Links that are absolute or lead out of the project are not sent, and this is said. `--also` refuses them, also in the middle of a path. |

## Fixed: the benches

`bench/test` tests the judges, without any model.

| Id | Finding | Fix |
|---|---|---|
| Td1a6461c | Trace judge accepts extra items and rejects correct multiline answers | The set of items in the answer must be the right one. |
| T95be50eb, T3611634b | Answers do not record the documentation or tasks they are about, and are reused after an edit | Each row has a hash of both. A file with answers about others is refused. |
| Td316cad2 | A placeholder answer is recorded as a failed diagnosis | Placeholders, and answers before any command, are asked again. If that does not help, the row is not counted. |
| Tcecf2d2d | JSON parsing over-captures when there are braces outside the object | The first object with the wanted keys is taken. |
| T67a72cbd, T3e8c7980, Ta023f549 | Counts are not compared with the causes they belong to | Each cause must have its own count. All wrong permutations fail in the test. |
| T6b73189b | An option passed to the program is scored as right | Only the words before the program count, as in the real parser. |
| T35db8d45 | The two kinds of models give different answer keys | Both give exactly the keys that were asked for. |
| T67057374 | Repeated model names schedule duplicate paid samples | Each model counts once. |
| T85266f74 | `--count 1000` passes for `--count 100` | The whole number is compared. |
| Te79ec04b | The error output of the `claude` program is dropped | It is part of the error. |
| Tadb94a2d | The trace game can be solved from its inputs | The cause is in files outside of what the agents see, and the depths look alike. |
| T6f9c03e4 | Contradictory diagnoses of the crawl game both pass | The program only printed that a connection was refused. Now it really tries one, so that diagnosis is true. |

## Refuted

| Id | Finding | Why |
|---|---|---|
| T509cb074 | A client that closes only its writing half loses its queued query | True, but wanted. It cannot be told from a client that has gone, and those must free their place at once: that is what the check is for. A comment in `gate.rs` says so now. |
| T93e3ea2a | `computer::now()` is not monotonic and returns 0 before 1970 | Times are stored in the journal and must be comparable after a restart, which a monotonic clock does not give. Every rate that is computed from it already has a guard against no or negative time, as has the display that the finding names. The rest is about code that does not exist. |

## What is left

- **The recorded answers are older than these fixes.** By the new judges, all right answers of the debugging game stay
  right, and two wrong ones are not counted. But `trace` and `crawl` have changed, so new results cannot be compared with
  old ones. Next step: play the game again when CLIENT.md or `logs` changes next.
- **Old rows do not say which documentation they are about**, and nobody knows it any more. New answers need a new file.
- **The crawl judge does not check the number of repetitions,** because the question does not ask for it.
