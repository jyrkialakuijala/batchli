# Stage 0: the baseline

Protection for a desktop with AI agents, using only systemd and two small scripts. It needs no administrator rights.
It shows how much is solved without Batchli, and Batchli has to do better (section 13 of [DESIGN.md](../DESIGN.md)).

| File | Purpose |
|---|---|
| `work.slice` | One memory cap for everything agents start, so that the desktop and the agents keep the rest |
| `work-precious.slice`, `work-other.slice` | 90 % and 10 % of the processor time when both want it, and a smaller cap for the others |
| `agent-shell` | Runs each shell command of an agent in a group of its own, and explains a memory kill |
| `work.conf` | Which directories are precious, and the cap of a single command |
| `agent-tabs.conf` | Asks `systemd-oomd` to spare terminal tabs |
| `test-agent-shell` | Checks that `agent-shell` changes nothing about a command |
| `work-log`, `work-log.service`, `work-log.timer` | A line of measurements every 60 s, and a summary |

The numbers suit a computer with 121 GiB of memory. Change them in the files before installing.

## Install

```
# Run in this directory. Only commands started after this are affected, not the ones that run now.
mkdir -p ~/.config/systemd/user/ptyxis-spawn-.scope.d ~/.config/batchli-baseline ~/.local/bin
cp work.slice work-precious.slice work-other.slice work-log.service work-log.timer ~/.config/systemd/user/
cp agent-tabs.conf ~/.config/systemd/user/ptyxis-spawn-.scope.d/
cp agent-shell work-log ~/.local/bin/
cp -n work.conf ~/.config/batchli-baseline/
systemctl --user daemon-reload
systemctl --user enable --now work-log.timer
# Then set PRECIOUS in ~/.config/batchli-baseline/work.conf
```

For Claude Code, add this to `~/.claude/settings.json`, with the full path. Sessions that are already
running may pick it up at once, so run `./test-agent-shell` first:

```json
{ "env": { "CLAUDE_CODE_SHELL_PREFIX": "/home/YOU/.local/bin/agent-shell" } }
```

## Use

```
work-log report                        # what happened so far
systemd-cgls --user-unit work.slice    # what runs now
```

## Remove

```
# Remove the CLAUDE_CODE_SHELL_PREFIX setting first.
systemctl --user disable --now work-log.timer
rm ~/.config/systemd/user/{work.slice,work-precious.slice,work-other.slice,work-log.service,work-log.timer}
rm ~/.config/systemd/user/ptyxis-spawn-.scope.d/agent-tabs.conf ~/.local/bin/{agent-shell,work-log}
systemctl --user daemon-reload
```

## What it does not do

- No queue: commands that fit under the caps all run at once, so many of them can still be slow together.
- Only Claude Code is covered. Commands of other agents run as before.
- No limit on graphics memory, disk space or disk speed.
- Work handed to another process, such as a running `screen`, a container engine or `systemd-run`, escapes. Give such
  jobs a cap of their own (`-p MemoryMax=`), or add `--slice=work-precious.slice` or `--slice=work-other.slice`.
- Files in `/tmp` are held in memory on some systems, and stay after a command has ended.
- If no control group can be made, the command runs without a cap, with a warning.
