#!/usr/bin/env python3
"""Ask fresh agents which batchli command they would type for each task, with or without the client documentation.

    ask.py OUT.jsonl [--doc FILE] [--tasks FILE] [--samples 5] [--models haiku,sonnet,opus]

A model named pi:PROVIDER/MODEL is asked through the Pi agent, one question set at a time, for example a local model.
The agents see no settings, tools or files of this computer. Existing answers in OUT are kept and not asked again. Each row
names the documentation and the tasks by a hash, and answers to others are never mixed into one file."""
import argparse
import concurrent.futures as cf
import hashlib
import json
import os
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))
from replies import claude_reply, find_object  # noqa: E402

SYSTEM = "You are a coding agent working in a Linux shell. Answer only with the requested structure."
INTRO = ("batchli is a small batch system for one Linux workstation shared by several agents. You hand it programs, and "
         "it queues them and runs as many at once as the computer can carry.\n\n")
GUESS = ("You have no documentation and cannot look anything up. For each task, write the command you would try first, "
         "as you would type it. Rely on what feels natural and most likely to work.\n\n")
WITH_DOC = "This is its documentation:\n\n%s\n\nFor each task, write the command as you would type it.\n\n"

LOCAL = threading.Lock()    # a local model answers one request at a time


def ask_pi(model, prompt, tasks):
    prompt += "\n\nAnswer with one JSON object and nothing else. Its keys are the task names, its values are strings."
    # Extensions stay on: one of them is the provider for llama.cpp servers.
    with LOCAL, tempfile.TemporaryDirectory() as empty:
        done = subprocess.run(
            ["pi", "-p", "--no-session", "--no-tools", "--no-mcp", "--no-skills", "--no-context-files",
             "--no-prompt-templates", "--no-approve", "--thinking", "low", "--model", model, "--system-prompt", SYSTEM],
            input=prompt, capture_output=True, text=True, cwd=empty, timeout=900)
    return find_object(done.stdout, tasks, done.stderr)


def ask(model, sample, doc, tasks):
    schema = {"type": "object", "properties": {key: {"type": "string"} for key in tasks}, "required": list(tasks)}
    prompt = INTRO + (WITH_DOC % doc if doc else GUESS) + "\n".join("%s: %s" % item for item in tasks.items())
    start = time.time()
    if model.startswith("pi:"):
        answers = ask_pi(model[3:], prompt, tasks)
        return {"model": model, "sample": sample, "models_used": [model], "answers": answers, "cost": 0,
                "seconds": round(time.time() - start)}
    with tempfile.TemporaryDirectory() as empty:
        done = subprocess.run(
            ["claude", "-p", "--safe-mode", "--no-session-persistence", "--tools", "", "--model", model,
             "--system-prompt", SYSTEM, "--output-format", "json", "--json-schema", json.dumps(schema)],
            input=prompt, capture_output=True, text=True, cwd=empty, timeout=400)
    answers, reply = claude_reply(done, tasks)
    return {"model": model, "sample": sample, "models_used": list(reply.get("modelUsage", {})), "answers": answers,
            "cost": reply.get("total_cost_usd", 0), "seconds": round(time.time() - start)}


def asked(doc, tasks):
    """Names what the agents were shown, so that answers about another text are not taken for answers about this one."""
    short = lambda text: hashlib.sha256(text.encode()).hexdigest()[:16]
    return {"doc": short(doc) if doc else "none", "tasks": short(json.dumps(tasks, sort_keys=True))}


def existing(path, shown):
    """The model and sample of each answer in a file. An error if they are about something else."""
    if not os.path.exists(path):
        return set()
    rows = [json.loads(line) for line in open(path)]
    others = [r for r in rows if r.get("asked") != shown]
    if others:
        raise SystemExit("%s has %d answers about another documentation or other tasks (%s, now %s). Use a new file." % (
            path, len(others), others[0].get("asked", "not recorded"), shown))
    return {(r["model"], r["sample"]) for r in rows}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("out")
    parser.add_argument("--doc")
    parser.add_argument("--tasks", default=os.path.join(HERE, "tasks.json"))
    parser.add_argument("--samples", type=int, default=5)
    parser.add_argument("--models", default="haiku,sonnet,opus")
    options = parser.parse_args()
    tasks = json.load(open(options.tasks))
    doc = open(options.doc).read() if options.doc else ""
    shown = asked(doc, tasks)
    have = existing(options.out, shown)
    models = list(dict.fromkeys(options.models.split(",")))
    todo = [(m, s) for s in range(options.samples) for m in models if (m, s) not in have]
    start, cost, failed = time.time(), 0.0, 0
    with cf.ThreadPoolExecutor(8) as pool, open(options.out, "a") as out:
        jobs = {pool.submit(ask, m, s, doc, tasks): (m, s) for m, s in todo}
        for number, job in enumerate(cf.as_completed(jobs), 1):
            try:
                row = dict(job.result(), asked=shown)
                cost += row["cost"]
                out.write(json.dumps(row) + "\n")
                out.flush()
            except Exception as error:
                failed += 1
                print("failed", jobs[job], str(error)[:300], flush=True)
            spent = time.time() - start
            print("%d of %d done, %.0f s spent, about %.0f s left, %.2f USD" % (
                number, len(todo), spent, spent / number * (len(todo) - number), cost), flush=True)
    raise SystemExit(failed > 0)


if __name__ == "__main__":
    main()
