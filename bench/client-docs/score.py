#!/usr/bin/env python3
"""Score answers of ask.py against the interface described in CLIENT.md.   score.py ANSWERS.jsonl...

right: does what was asked. error: batchli would refuse it and name the right form. silent: runs, but does something else."""
import collections
import json
import re
import shlex
import sys

ITEMS = r"(:::: ?|-a |--arg-file )%s"
SEED = r"^batchli run\b(?=.*\./generate --seed \{\}).*" + ITEMS % r"seeds\.txt"
TRAIN = r"^batchli run\b.*\./train --config a\.toml"
PRODUCT = r"\./encode \{1\} \{2\}.*::: 50 75 90 ::: a\.png b\.png"
RIGHT = {
    "map_file": SEED, "map_inline": r"^batchli run\b.*\./generate --seed \{\} ::: (\{1\.\.100\}|\$\(seq 1 100\))",
    "map_product": r"^batchli run\b.*" + PRODUCT,
    "map_columns": r"^batchli run\b(?=.*--colsep '?\\\\?t'?)(?=.*\./compare \{1\} \{2\}).*" + ITEMS % r"pairs\.tsv",
    "map_pipe": r"^batchli run\b(?=.*['\"]zcat \{\} \| wc -l['\"]).*" + ITEMS % r"list\.txt",
    "run_single": TRAIN, "name": SEED + "|", "limit_parallel": SEED, "memory": SEED, "threads": SEED, "gpu": TRAIN,
    "time_limit": SEED, "restartable": TRAIN, "preview": SEED, "status": r"^batchli status$",
    "output_text": r"^batchli logs sweep7[ /]17$", "wait_all": r"^batchli wait sweep7( --timeout \S+)?$",
    "wait_some": r"^batchli wait sweep7(?=.* --count 50(?!\S))(?=.* --timeout (10m|600s?)\b)", "partial": r"^batchli results sweep7$",
    "stop_gently": r"^batchli stop sweep7( --reason .*)?$", "continue": r"^batchli resume sweep7$",
    "end_now": r"^batchli kill sweep7$", "retry_failed": r"^batchli retry sweep7 --failed$",
    "new_version": r"^batchli rerun sweep7 --program \./generate2$",
    "replace_program": r"^batchli update sweep7 --program \./generate$",
    "after": r"^batchli run\b(?=.*--after sweep7).*\./evaluate", "exclusive": TRAIN, "extra_file": SEED,
    "report_result": r"batchli report score=0\.91|@batchli score=0\.91.*>&2",
    "output_place": r"cp (-\w+ )?\"?result\.png\"? \"?\$\{?BATCHLI_OUTPUT_DIR\}?\"?/?",
}
HELD_OUT = {
    "h_render": r"^batchli run\b(?=.*--name frames)(?=.*--timeout (90s?|1\.5m)\b)(?=.*--gpus 1\b).*\./render --frame \{\} ::: (\{0\.\.499\}|\$\(seq 0 499\))",
    "h_csv": r"^batchli run\b(?=.*--colsep '?,'?)(?=.*\./fit (--rate \{2\} --model \{1\}|--model \{1\} --rate \{2\})).*" + ITEMS % r"jobs\.csv",
    "h_pipe": r"^batchli run\b(?=.*(['\"])sort \{\} \| uniq -c > \"?\$\{?BATCHLI_OUTPUT_DIR\}?\"?/counts\.txt\"?\1).*::: \*\.log",
    "h_seeds": r"^batchli run\b.*\./sim --size \{1\} --seed \{2\}.*::: (10 100|\{10,100\}) ::: (\{1\.\.20\}|\$\(seq 1 20\))",
    "h_chain": r"^batchli run\b(?=.*--after frames)(?=.*--name movie).*\./join",
    "h_log": r"^batchli logs frames[ /]250$",
    "h_wait": r"^batchli wait frames(?=.* --count 100(?!\S))(?=.* --timeout (5m|300s?)\b)",
    "h_fix": r"^batchli update frames --program \./render( ?(;|&&) batchli retry frames --failed)?$",
    "h_compare": r"^batchli rerun frames --program \./render_fast( ?(;|&&) batchli (wait|results) frames( --timeout \S+)?)*$",
    "h_measure": r"^batchli run\b(?=.*--exclusive)(?=.*--cpus 1\b).*\./bench",
    "h_report": r"batchli report (loss=0\.2 steps=500|steps=500 loss=0\.2)|@batchli (loss=0\.2 steps=500|steps=500 loss=0\.2).*>&2",
    "h_abandon": r"^batchli kill frames( --reason .*)?$",
}
DELETE = {
    "d_old": r"^batchli delete (--old sweep7|sweep7 --old)$",
    "d_all": r"^batchli delete sweep7$",
}
RIGHT.update(HELD_OUT)
RIGHT.update(DELETE)
OPTION = {"name": r"--name sweep7", "limit_parallel": r"-j ?4\b", "memory": r"--mem 20G", "threads": r"--cpus 8\b",
          "gpu": r"--gpus 1\b", "time_limit": r"--timeout (10m|600s?)\b", "restartable": r"--retries [1-9]",
          # So far --send only checks that the file exists: this measures agreement with the documentation.
          "preview": r"--dry-run\b", "exclusive": r"--exclusive\b", "extra_file": r"--send model\.bin"}
KNOWN = set("--name --colsep --timeout --count --mem --cpus --gpus --send --exclusive --retries --after --failed --program "
            "--dry-run --reason --old --arg-file -a -j --".split())
VALUED = set("--name --colsep --timeout --count --mem --cpus --gpus --send --retries --after --program --reason --arg-file --env "
             "-a -j".split())
VERBS = set("run wait results status logs stop resume kill retry update rerun delete report".split())
ANSWERS = {"q_client_dies": "yes", "q_repeat": "no", "q_twice": "yes", "q_shared_file": "no", "q_memory": "no",
           "q_oom": "no", "q_single_retry": "no", "q_order": "no", "q_nested": "no", "q_human_kill": "no",
           "q_failed_output": "no", "q_unit": "90", "q_update": "no"}


def own_words(text):
    """The words of batchli itself: it stops at the first one that is no option, and all others belong to the program."""
    try:
        words = shlex.split(text)
    except ValueError:
        words = text.split()
    at = 2
    while at < len(words) and words[at].startswith("-") and words[at] != "--":
        at += 2 if words[at] in VALUED else 1
    return words[:at]


def judge(task, text):
    text = re.sub(r"\s+", " ", text.strip().replace("'\\t'", "'\\t'"))
    if task in ANSWERS:
        return "right" if re.sub(r"[^a-z0-9]", "", text.lower()) == ANSWERS[task] else "silent"
    own = own_words(text)
    if re.search(RIGHT[task].rstrip("|"), text) and re.search(OPTION.get(task, ""), " ".join(own)):
        return "right"
    words = text.split()
    if words[:1] != ["batchli"] or len(words) < 2:
        return "silent"
    # Only `run` takes a program after its options, or after "--".
    own, known = (own, KNOWN) if words[1] == "run" else (words, KNOWN - {"--"})
    unknown = [w for w in own if w.startswith("-") and w not in known and not re.fullmatch(r"-j\d+", w)]
    return "error" if words[1] not in VERBS or unknown else "silent"


def main():
    for path in sys.argv[1:]:
        total, wrong = collections.defaultdict(collections.Counter), collections.Counter()
        for row in map(json.loads, open(path)):
            for task, text in row["answers"].items():
                if task not in RIGHT and task not in ANSWERS:
                    print("ignored an answer to a task that was not asked:", row["model"], task)
                    continue
                verdict = judge(task, text)
                total[row["model"]][verdict] += 1
                if verdict != "right":
                    wrong[(task, verdict, row["model"], text.strip().replace("\n", " ; ")[:120])] += 1
        print("\n" + path)
        for model, counts in sorted(total.items()):
            n = sum(counts.values())
            print("  %-7s right %3.0f %%   refused with a hint %3.0f %%   silently different %3.0f %%   of %d" % (
                model, *(100 * counts[k] / n for k in ("right", "error", "silent")), n))
        for key, count in sorted(wrong.items(), key=lambda x: (x[0][1] != "silent", -x[1]))[:22]:
            print("   ", count, *key, sep="  ")


if __name__ == "__main__":
    main()
