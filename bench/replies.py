"""What the benches that ask agents have in common: taking the answer out of what an agent program printed."""
import json


def find_object(text, keys, error="", some=False):
    """The first JSON object in the text that has all these keys as strings, or at least one of them if `some`: then the
    others are empty. Prose around it may contain braces too."""
    decoder, problem = json.JSONDecoder(), "no JSON object"
    at = text.find("{")
    while at >= 0:
        try:
            found, _ = decoder.raw_decode(text, at)
        except ValueError:
            found = None
        if isinstance(found, dict):
            missing = [k for k in keys if not isinstance(found.get(k), str)]
            if not missing or (some and len(missing) < len(keys)):
                return {k: "" if k in missing else found[k] for k in keys}
            problem = "no answer for " + ", ".join(missing)
        at = text.find("{", at + 1)
    raise RuntimeError("%s: %s" % (problem, (text + error)[-300:]))


def claude_reply(done, keys):
    """The answers in what `claude -p --output-format json` printed, only those asked for, and the whole reply."""
    try:
        reply = json.loads(done.stdout)
    except ValueError:
        reply = None
    if not isinstance(reply, dict):
        # Such as an unknown option, or nobody is logged in.
        raise RuntimeError("claude ended with %s: %s" % (done.returncode, (done.stderr.strip() or done.stdout)[-300:]))
    answers = reply.get("structured_output")
    if not isinstance(answers, dict):
        raise RuntimeError("claude ended with %s: %s" % (done.returncode, str(reply.get("result"))[:300]))
    missing = [k for k in keys if not isinstance(answers.get(k), str)]
    if missing:
        raise RuntimeError("no answer for " + ", ".join(missing))
    return {k: answers[k] for k in keys}, reply
