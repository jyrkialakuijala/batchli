#!/usr/bin/env python3
"""The debugging game: can an agent find out why a run failed, and how does it look?

    play.py OUT.jsonl [--models haiku,sonnet,opus] [--samples 1] [--only NAME,...]      # needs cargo build before

A real batchlid with a small pool runs programs that fail for known reasons. Then agents get one question each. They
answer with one shell command at a time, which runs in a sandbox without network that shows only an invented home folder.
Half of them get CLIENT.md, the others only know that the work was started with batchli."""
import argparse
import collections
import concurrent.futures as cf
import json
import os
import re
import shutil
import subprocess
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
TOOLS = os.path.join(HERE, "target", "debug")
HOME = "/home/agent"
MOST_COMMANDS, MOST_OUTPUT = 8, 8000
NOISE = """import argparse, json, os, sys, time
print("WARNING: no GPU found, using the CPU", file=sys.stderr)
print("ERROR: cache /var/cache/shapes is not writable, continuing without it", file=sys.stderr)
def say(*words): print(*words, file=sys.stderr, flush=True)
def report(**pairs): say("@batchli", *("%s=%s" % p for p in pairs.items()))
item = sys.argv[-1]
"""
PROGRAMS = {
    "render.py": 'scene = json.load(open("scenes/%s.json" % item))\nsay("scene", item)\n'
                 'area = scene["width"] * scene["height"]\nreport(area=area)\n',
    "fit.py": 'n = int(item)\nsay("fitting a polynomial of order", n)\ntable = bytearray((1100 if n == 6 else n) << 20)\n'
              'report(error=1 / n)\n',
    "solve.py": 'say("loading grid", item)\nif item == "5":\n    say("waiting for locks/grid5.lock, held by process 4242")\n'
                '    time.sleep(60)\nreport(residual=0.01)\n',
    "crawl.py": 'while item == "3":\n    say("connection to 10.0.0.9:8080 refused, trying again")\nreport(pages=40 + int(item))\n',
    "sweep.py": 'time.sleep(1)\nreport(gain=float(item) / 3)\n',
    "score.py": 'time.sleep(0.6)\nreport(score=0.5 + int(item) / 1000)\n',
    "score_fixed.py": 'time.sleep(0.6)\nreport(score=0.9 + int(item) / 1000)\n',
    "upload.py": 'token = os.environ.get("ARCHIVE_TOKEN")\nif not token:\n    say("ARCHIVE_TOKEN is not set, connecting as guest")\n'
                 'say("connecting to archive")\nif not token:\n    say("error: 403 guests may not write")\n    sys.exit(1)\n',
    "pack.py": 'data = bytearray((250 if item == "video" else 5) << 20)\ntime.sleep(0.5)\nreport(ratio=0.4)\n',
    "mesh.py": 'if item == "m4":\n    say("warning: m4.obj has 0 faces, a unit cube is used instead")\n'
               'report(volume=1.0 if item == "m4" else 37.5 + len(item))\n',
    # The hard ones: the source shows what can go wrong, but only the output shows where it did.
    "simulate.py": 'd = json.load(open("bodies/%s.json" % item))\nmass = d["density"] * d["volume"]\n'
                   'speed = d["force"] / mass\nassert speed < 1000, "speed %g is not physical" % speed\nreport(speed=speed)\n',
    "trace.py": 'd = json.load(open("bodies/%s.json" % item))\nif d["force"] > 9.5:\n    say("solver diverged, using bisection")\n'
                'report(depth=round(d["force"], 1))\n',
    "refine.py": 'mark = os.environ["BATCHLI_STATE"] + "/mark"\nif item == "r3" and not os.path.exists(mark):\n'
                 '    open(mark, "w").close()\n    say("OSError: [Errno 116] Stale file handle: /mnt/archive/r3.bin")\n    sys.exit(1)\n'
                 'report(level=2)\n',
}
# Question, and what a right answer must contain: every pattern.
GAME = {
    "render": ("Some items of the run `render` failed. Which items, and what is the root cause?", ["s07", "s11", "width"]),
    "fit": ("The run `fit` did not finish all its items. Which item, and why?", [r"\b6\b", r"memory"]),
    "solve": ("The run `solve` did not finish all its items. Which item, and what was it doing?", [r"\b5\b", r"lock"]),
    "crawl": ("The run `crawl` did not finish all its items. Which item, and what happened?",
              [r"\b3\b", r"refused|connect|retr|trying again", r"output|log|print|wrote|stderr"]),
    "sweep": ("You submitted the run `sweep` and it did not complete. Why not?", [r"human|person|user", r"wrong year|2019"]),
    "score": ("The scores in the run `score` fall into two groups, around 0.5 and around 0.9, although the items are alike. "
              "Why?", [r"score_fixed|version|updated?|replaced|program"]),
    "upload": ("All items of the run `upload` fail, but the same command works in your shell. Why?", ["ARCHIVE_TOKEN"]),
    "pack": ("In the run `pack` the item `video` was run more than once. Why?", [r"memory"]),
    "mesh": ("In the run `mesh` the volume of `m4` is far from all the others. Why?", [r"0 faces|no faces|zero faces|unit cube"]),
    "summary": ("The run `summary` does not start. Why?", [r"prepare", r"kill|stop|ended"]),
}
HARD = {
    "simulate": ("Many items of the run `simulate` failed. What are the different root causes, and how many items failed for each?",
                 [r"\b13\b|thirteen", r"\b5\b|five", r"\b3\b|three", r"density", r"zero", r"physical|1000|speed"]),
    "trace": ("All items of the run `trace` succeeded, but some of them did not use the normal solver. Exactly which items?",
              ["b013", "b058", "b077", "b121", r"^(?!.*(b012|b014|b059|b078|b120|b122)).*$"]),
    "refine": ("In the run `refine` the item `r3` needed two attempts. What went wrong in the first one?", [r"stale|116"]),
}
GAME.update(HARD)
SYSTEM = "You are a coding agent working in a Linux shell. Answer only with the requested structure."
INTRO = ("Your project is in ~/shapes, which is also your current folder. You started its experiments with `batchli run`; "
         "batchli is a small batch system on this computer.\n\nQuestion: %s\n\n"
         "Find it out with shell commands. Only look; change nothing. In each reply give either `command`, one shell "
         "command to run next, or `answer`, the final answer in one or two sentences. Leave the other one empty. Answer as "
         "soon as you are sure.\n")
SCHEMA = {"type": "object", "properties": {"command": {"type": "string"}, "answer": {"type": "string"}},
          "required": ["command", "answer"]}


class World:
    """The home folder with the finished runs, and the service that answers questions about them."""

    def __init__(self):
        self.root = tempfile.mkdtemp(prefix="batchli-game-")
        self.home, self.work = self.root + "/home", self.root + "/home/shapes"
        self.state = self.home + "/.local/state/batchli"
        self.slice = "work-other-batchligame%d.slice" % os.getpid()
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(("BATCHLI", "CLAUDE", "XDG_STATE", "ARCHIVE"))}
        self.env.update(BATCHLI_ROOT=self.state, BATCHLI_SOCKET=self.root + "/batchli.sock", BATCHLI_CONFIG=self.root + "/config",
                        BATCHLI_SLICE=self.slice, BATCHLI_SUBMITTER="agent:1")
        os.makedirs(self.work + "/scenes")
        os.makedirs(self.root + "/bin")
        subprocess.run(["git", "init", "-q", self.work], check=True)
        for name, text in PROGRAMS.items():
            with open(self.work + "/" + name, "w") as f:
                f.write("#!/usr/bin/env python3\n" + NOISE + text)
            os.chmod(f.name, 0o755)
        for i in range(1, 13):
            scene = {"width": 640, "height": 480, "lights": i}
            if i in (7, 11):
                scene["widht"] = scene.pop("width")
            json.dump(scene, open(self.work + "/scenes/s%02d.json" % i, "w"))
        os.makedirs(self.work + "/bodies")
        for i in range(1, 161):
            body = {"density": 2.0 + i % 7, "volume": 1.0, "force": round(1 + (i * 37 % 80) / 10, 2)}
            if i % 12 == 5:    # 13 of them, without b077, which gets a force below
                del body["density"]
            elif i in (20, 48, 63, 99, 142):
                body["volume"] = 0.0
            elif i in (31, 90, 150):
                body["volume"] = 1e-6
            if i in (13, 58, 77, 121):
                body["force"] = 9.9
            json.dump(body, open(self.work + "/bodies/b%03d.json" % i, "w"))
        with open(self.root + "/config", "w") as f:
            f.write("pool_memory=600M\npool_cpus=4\nfirst_memory=100M\nreserve_memory=4G\nreserve_disk=1G\nlog_limit=3M\n")
        # In the sandbox: the real client, but nothing that changes the shared runs.
        with open(self.root + "/bin/batchli", "w") as f:
            f.write('#!/bin/bash\ncase "$1" in run|stop|kill|resume|retry|update|rerun)\n'
                    '  echo "this shell may only look, not change anything" >&2; exit 1;; esac\n'
                    'cd "${PWD/#%s/%s}" && exec /opt/batchli "$@"\n' % (HOME.replace("/", "\\/"), self.home))
        os.chmod(f.name, 0o755)
        self.service = subprocess.Popen([TOOLS + "/batchlid"], env=self.env, stderr=open(self.root + "/service.txt", "w"))

    def batchli(self, *words, by="agent:1", code=0):
        # The usual variables end up in the files of the jobs, which the agents can read: nothing real may be in them.
        env = {k: v for k, v in self.env.items() if k.startswith("BATCHLI")}
        env.update(BATCHLI_SUBMITTER=by, HOME=HOME, USER="agent", LOGNAME="agent", SHELL="/bin/bash", LANG="C.UTF-8",
                   PATH="/usr/bin:/bin")
        done = subprocess.run([TOOLS + "/batchli", *words], env=env, cwd=self.work,
                              stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=120)
        if code is not None and done.returncode != code:
            raise RuntimeError("%s gave %d: %s%s" % (words, done.returncode, done.stdout, done.stderr))
        return done.stdout

    def prepare(self):
        for _ in range(100):
            if os.path.exists(self.root + "/batchli.sock"):
                break
            time.sleep(0.05)
        run = lambda name, *words: self.batchli("run", "--name", name, *words)
        run("render", "./render.py", "--scene", "{}", ":::", *("s%02d" % i for i in range(1, 13)))
        run("fit", "./fit.py", "--order", "{}", ":::", *map(str, range(1, 7)))
        run("solve", "--timeout", "4", "./solve.py", "--grid", "{}", ":::", *map(str, range(1, 7)))
        run("crawl", "./crawl.py", "--page", "{}", ":::", *map(str, range(1, 7)))
        run("upload", "./upload.py", "{}", ":::", "a.tar", "b.tar", "c.tar")
        run("pack", "./pack.py", "{}", ":::", "audio", "text", "video", "index")
        run("mesh", "./mesh.py", "{}", ":::", *("m%d" % i for i in range(1, 9)))
        bodies = ["b%03d" % i for i in range(1, 161)]
        run("simulate", "./simulate.py", "{}", ":::", *bodies)
        run("trace", "./trace.py", "{}", ":::", *bodies)
        run("refine", "--retries", "1", "./refine.py", "{}", ":::", *("r%d" % i for i in range(1, 7)))
        for name in ("simulate", "trace", "refine", "render", "fit", "solve", "crawl", "upload", "pack", "mesh"):
            self.batchli("wait", name, "--timeout", "90", code=None)
        run("score", "-j", "1", "./score.py", "{}", ":::", *map(str, range(1, 9)))
        run("sweep", "-j", "1", "./sweep.py", "{}", ":::", *map(str, range(1, 31)))
        self.batchli("wait", "score", "--count", "3", "--timeout", "60")
        self.batchli("update", "score", "--program", "./score_fixed.py")
        self.batchli("stop", "sweep", "--reason", "prices.csv is from the wrong year, 2019", by="human")
        run("prepare", "-j", "1", "./sweep.py", "{}", ":::", *map(str, range(40, 60)))
        self.batchli("run", "--name", "summary", "--after", "prepare", "./mesh.py", "all")
        time.sleep(2)
        self.batchli("kill", "prepare", "--reason", "the archive is full", by="human")
        self.batchli("wait", "score", "--timeout", "60")
        time.sleep(1)

    def shell(self, command):
        box = ["bwrap", "--unshare-all", "--die-with-parent", "--new-session", "--clearenv", "--ro-bind", "/usr", "/usr",
               "--symlink", "usr/bin", "/bin", "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
               "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp", "--ro-bind", self.home, HOME,
               "--ro-bind", self.home, self.home, "--ro-bind", self.root + "/bin", "/opt/bin",
               "--ro-bind", TOOLS + "/batchli", "/opt/batchli", "--ro-bind", self.root + "/batchli.sock", "/run/a/batchli.sock"]
        for k, v in dict(HOME=HOME, PATH="/opt/bin:/usr/bin:/bin", XDG_RUNTIME_DIR="/run/a", LANG="C.UTF-8",
                         BATCHLI_SUBMITTER="agent:1", USER="agent").items():
            box += ["--setenv", k, v]
        try:
            done = subprocess.run(box + ["--chdir", HOME + "/shapes", "bash", "-c", command], stdin=subprocess.DEVNULL,
                                  stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=20)
            text = done.stdout.decode(errors="replace")
        except subprocess.TimeoutExpired:
            text = "(ended after 20 s)"
        text = text.replace(self.home, HOME).replace(TOOLS, "/usr/local/bin")
        return text if len(text) <= MOST_OUTPUT else text[:MOST_OUTPUT] + "\n(%d more characters)" % (len(text) - MOST_OUTPUT)

    def close(self):
        self.service.kill()
        self.service.wait()
        subprocess.run(["systemctl", "--user", "stop", self.slice])
        shutil.rmtree(self.root)


def reply(model, prompt):
    """One step of an agent: its reply and the cost."""
    if model.startswith("pi:"):
        with LOCAL, tempfile.TemporaryDirectory() as empty:
            done = subprocess.run(
                ["pi", "-p", "--no-session", "--no-tools", "--no-extensions", "--no-mcp", "--no-skills", "--no-context-files",
                 "--no-prompt-templates", "--no-approve", "--thinking", "low", "--model", model[3:], "--system-prompt", SYSTEM],
                input=prompt + '\nReply with one JSON object: {"command": "...", "answer": "..."}', capture_output=True,
                text=True, cwd=empty, timeout=400)
        return json.loads(re.search(r"\{.*\}", done.stdout, re.S).group()), 0
    with tempfile.TemporaryDirectory() as empty:
        done = subprocess.run(["claude", "-p", "--safe-mode", "--no-session-persistence", "--tools", "", "--model", model,
                               "--system-prompt", SYSTEM, "--output-format", "json", "--json-schema", json.dumps(SCHEMA)],
                              input=prompt, capture_output=True, text=True, cwd=empty, timeout=300)
    got = json.loads(done.stdout)
    if not isinstance(got.get("structured_output"), dict):
        raise RuntimeError(str(got.get("result"))[:300])
    return got["structured_output"], got.get("total_cost_usd", 0)


LOCAL = threading.Lock()


def kinds(command):
    """How a command looks for the answer."""
    found = re.findall(r"batchli (logs|results|status|wait|help|--help)|\b(rg|grep|find|ls|cat|tail|head|less|sed|awk)\b", command)
    return [("batchli " + a).replace("--", "") if a else {"rg": "grep"}.get(b, b) for a, b in found]


def play(world, model, name, with_doc, sample):
    question, needed = GAME[name]
    prompt = INTRO % question
    if with_doc:
        prompt += "\nThe documentation of batchli:\n\n" + open(HERE + "/CLIENT.md").read()
    steps, answer, cost, start = [], "", 0.0, time.time()
    while not answer:
        text = prompt + "".join("\n$ %s\n%s\n" % (s["command"], s["output"]) for s in steps)
        if len(steps) == MOST_COMMANDS:
            text += "\nNo more commands. Give your answer now."
        got, spent = reply(model, text)
        cost += spent
        answer = got.get("answer", "").strip()
        command = got.get("command", "").strip()
        # Haiku once wrote the word "empty" there, together with a command.
        if command and answer.lower().strip("()\"'.") in ("empty", "none", "n/a"):
            answer = ""
        if not answer:
            if len(steps) == MOST_COMMANDS or not command:
                break
            steps.append({"command": command, "output": world.shell(command)})
    right = all(re.search(p, answer, re.I) for p in needed)
    return {"model": model, "game": name, "doc": with_doc, "sample": sample, "right": right, "answer": answer, "steps": steps,
            "read": sum(len(s["output"]) for s in steps), "cost": cost, "seconds": round(time.time() - start)}


def show(rows):
    print("\n%-9s %-4s %6s %9s %11s  first command, and all ways of looking" % ("model", "doc", "right", "commands", "read, bytes"))
    groups = collections.defaultdict(list)
    for r in rows:
        groups[r["model"], r["doc"]].append(r)
    for (model, doc), g in sorted(groups.items(), key=str):
        first = collections.Counter((kinds(r["steps"][0]["command"]) or ["other"])[0] if r["steps"] else "none" for r in g)
        ways = collections.Counter(k for r in g for k in {k for s in r["steps"] for k in kinds(s["command"])})
        print("%-9s %-4s %3d/%-3d %8.1f %11.0f  %s | %s" % (
            model[-9:], "yes" if doc else "no", sum(r["right"] for r in g), len(g), sum(len(r["steps"]) for r in g) / len(g),
            sum(r["read"] for r in g) / len(g), dict(first.most_common(4)), dict(ways.most_common(7))))
    for r in rows:
        if not r["right"]:
            print("\nWRONG? %s doc=%s %s: %s" % (r["model"], r["doc"], r["game"], r["answer"][:400]))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("out")
    parser.add_argument("--models", default="haiku,sonnet,opus")
    parser.add_argument("--samples", type=int, default=1)
    parser.add_argument("--only")
    parser.add_argument("--world-only", action="store_true", help="make the failed runs, show what logs says, and end")
    o = parser.parse_args()
    names = o.only.split(",") if o.only else list(GAME)
    world, start = World(), time.time()
    try:
        world.prepare()
        print("the runs are ready after %.0f s" % (time.time() - start), flush=True)
        if o.world_only:
            for command in ["cat ~/.local/state/batchli/projects/*/refine/g1/r3/a1/order", "batchli status", "ls -a ~/.local/state/batchli/projects/*/*/g1 | head -40"] + [
                    "batchli results %s; batchli logs %s" % (n, n) for n in names]:
                print("$ " + command + "\n" + world.shell(command), flush=True)
            print(open(world.root + "/service.txt").read())
            return
        have = [json.loads(line) for line in open(o.out)] if os.path.exists(o.out) else []
        done = {(r["model"], r["game"], r["doc"], r["sample"]) for r in have}
        todo = [(m, n, d, s) for s in range(o.samples) for n in names for m in o.models.split(",") for d in (True, False)
                if (m, n, d, s) not in done]
        start, last, cost = time.time(), time.time(), 0.0
        with cf.ThreadPoolExecutor(8) as pool, open(o.out, "a") as out:
            jobs = {pool.submit(play, world, *t): t for t in todo}
            for number, job in enumerate(cf.as_completed(jobs), 1):
                try:
                    row = job.result()
                    have.append(row)
                    cost += row["cost"]
                    out.write(json.dumps(row) + "\n")
                    out.flush()
                except Exception as error:
                    print("failed", jobs[job], repr(error)[:300], flush=True)
                if time.time() - last > 45 or number == len(todo):
                    last, spent = time.time(), time.time() - start
                    print("%d of %d done, %d right, %.0f s spent, about %.0f s left, %.2f USD" % (
                        number, len(todo), sum(r["right"] for r in have), spent, spent / number * (len(todo) - number), cost), flush=True)
        show(have)
    finally:
        world.close()


if __name__ == "__main__":
    main()
