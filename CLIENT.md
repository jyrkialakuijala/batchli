# batchli for agents

A queue for heavy commands on a shared computer. `batchli run` works like GNU parallel, but queued, memory-capped and
resumable. Do not start heavy work any other way.

```
batchli run --name NAME ./prog --seed {} ::: {1..100}   # items here; or :::: FILE, or -a FILE, one item per line
batchli run --name NAME 'zcat {} | wc -l' :::: FILE     # quote the whole command to use a pipe
batchli run --name NAME ./train --config a.toml         # no items: a single command
batchli wait NAME --count 50 --timeout 9m               # blocks until 50 items are done, or 9 minutes; never poll
batchli results NAME                                    # results so far, compared with the previous version
```

| To | Use |
|---|---|
| Combine or split items | `::: a b ::: 1 2` or `--colsep '\t'`, then `{1} {2}` |
| Look | `status`, `run --dry-run ...` |
| Find out why | `logs NAME ITEM`: the end of its output, and what Batchli did to it and why. `logs NAME`: all failures, grouped by their last line |
| End | `stop NAME` (then `resume NAME` continues), `kill NAME` (for good) |
| Repeat failed items | `retry NAME --failed` |
| Fix a bug, keep finished items | `update NAME --program ./prog`, then `retry NAME --failed` if some failed |
| Compare a new version on the same items | `rerun NAME --program ./prog2` |
| Ask the local AI model | `pi`, as below. Not a job, and Batchli limits its queries |
| Have a project reviewed | `batchli-review FOLDER`: Lenses on the local AI model. Returns at once; then `wait review-FOLDER`, `logs review-FOLDER` |
| Start after another | `run --after NAME ...` |
| Free disk space | `delete NAME --old`: the files of all but the newest version. `delete NAME`: of all. Results stay |
| Limit | `--timeout 10m` for each item, `-j 4` |
| Need | `--gpus 1`, `--cpus 8`, `--send FILE` (a file the program reads; no effect yet, as all jobs run on this computer), `--exclusive` (to measure speed) |

To grep: `~/.local/state/batchli/projects/PROJECT-*/NAME/g1/` has `log` (starts, ends with `cause=`, and why), `results.tsv`,
and for each item `ITEM/a1/stdout` and `stderr`. `g2` is the second version, `a2` the second attempt.

In your program, for one item:

```
batchli report score=0.91              # any key=number; or print "@batchli score=0.91" on stderr
cp picture.png "$BATCHLI_OUTPUT_DIR/"  # kept only if the program exits with 0
```

Sub-experts on the local AI model are Pi sessions of your own. Start `pi` yourself, outside the queue, with all it can do:

```
pi -p --session-id expert-1 --tools read,grep,find,ls 'Can two jobs in src/queue.rs get the same place?' < /dev/null
pi -p --session-id expert-1 'Show the lines that prove it.' < /dev/null           # goes on, and remembers everything
pi -p --fork expert-1 --session-id expert-2 'Now argue the opposite.' < /dev/null # a copy; expert-1 stays as it was
```

- Have as many sessions as you like. Each query to the model waits by itself until there is room, and an idle session takes
  none. `status` shows the queries. A slow answer is often a waiting one, so do not start it again.
- Send one question at a time to a session. Sessions belong to the current folder and stay on the disk.
- `--mode json` prints every step, also the calls of tools. `--mode rpc` drives a session with commands on its input.
- With `-p`, close the input as above, or `pi` waits for its end.
- Without `--tools` a session can also change files and run commands. It is a small model: check what it says.

What you cannot guess:

- **Memory is learned.** Leave out `--mem` and `-j` unless you know better. A job that needs more gets it while it runs, if
  there is any. An item killed for memory is retried with more.
- **An item may run twice.** Write only to `$BATCHLI_OUTPUT_DIR`, never to a shared file. A single command is not repeated
  unless you give `--retries N`.
- **Your call may end; the work goes on.** The same command again attaches to the running work, it does not start a copy.
- **`wait` tells by its exit code**: 0 done, 1 failed or stopped, 124 its time limit passed, 69 the service stayed away for
  60 s, so nothing is known about the work, which goes on. It survives a restart of the service.
- **Items run in random order**, so early results are a fair sample. Stop early when the answer is clear.
- **Only the usual variables are passed on**, such as `PATH`. For others: `--env NAME`, or `--env NAME=VALUE`. Their
  values are deleted when the work ends, so `retry` and `rerun` need `--env NAME` again. Keep keys out of the command.
- **Old files go.** Output of failed items is deleted after 7 days, stdout and stderr after 30 days, or sooner when the
  disk is nearly full. Output of finished items stays until you `delete` it.
- **Print little.** An item that writes more than 1 GiB to stdout and stderr is ended.
- **Programs must not call** `batchli run` or `wait`.
- **If a human stopped or killed it**, do not submit it again. Ask.
- Every reply ends with `next=`, a safe next step. Times without a unit are seconds.
