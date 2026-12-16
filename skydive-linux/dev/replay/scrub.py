#!/usr/bin/env python3
"""Turn a Skydive task recording into a replay scenario, keeping only what
the server commanded and when.

    scrub.py RECORDING.jsonl OUT.json --name NAME [--from-ms A] [--to-ms B]
             [--max-delay-ms 1500] [--about TEXT]

A recording ($XDG_STATE_HOME/codex-skydive-linux/sessions/*.jsonl) holds the
context (custom instructions), the memory (encrypted items, task titles),
labels and what the user typed. None of that is kept. What is kept:

- `computer.commands` batches (begin/delta/ready/cancelled), renumbered
  from batch 1, with command ids renamed c1, c2, ...;
- `computer.safety.started` / `finished`, with check ids renamed;
- the picture size the commands were planned on (from the context's
  "Screen W×H" only);
- each batch's timing: the results that came before it (since the step
  before) and the pause after them, capped at --max-delay-ms.

Text is replaced: `computer.text` and streamed text deltas by neutral
lowercase words of the same length (line breaks and tabs kept, as keys),
ink text by "note N", a review's action by "the action", labels dropped.
Capture times become ages (`capture_age_ms`: how old the frame the model
planned on was when the batch came, from the recording's telemetry clock,
or estimated from the freshest command where it has none); the replay
turns them back into capture times on its own clock. Recorded
outcomes are not copied as expectations, except `failed/invalid_command`,
which the decoder decides alone: the default expectation is `succeeded`,
since nobody's hand is on a stand. Review the output before committing.

Runs offline and sends nothing anywhere.
"""

import argparse
import json
import re
import sys

WORDS = "the quick brown fox jumps over a lazy dog while skydive types this text "


def neutral(text):
    out, i = [], 0
    for ch in text:
        if ch in "\n\t":
            out.append(ch)
        else:
            out.append(WORDS[i % len(WORDS)])
            i += 1
    return "".join(out).replace("  ", " a")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("recording")
    ap.add_argument("out")
    ap.add_argument("--name", required=True)
    ap.add_argument("--about", default="")
    ap.add_argument("--from-ms", type=int, default=0)
    ap.add_argument("--to-ms", type=int, default=10**12)
    ap.add_argument("--max-delay-ms", type=int, default=1500)
    ap.add_argument("--skip-ink", action="store_true", help="leave ink commands out")
    a = ap.parse_args()

    # The recording's wall clock against at_ms: from telemetry stamps, else
    # assume the freshest command was planned on a frame 300 ms old.
    lines = [json.loads(line) for line in open(a.recording, encoding="utf-8")]
    stamps = [r["observed_at_ntp_ms"] - d["at_ms"]
              for d in lines if isinstance(d.get("msg"), dict)
              and d["msg"].get("type") == "telemetry.report"
              for r in d["msg"].get("records", []) if "observed_at_ntp_ms" in r]
    captures = [u["input_video_capture_ntp_ms"] - d["at_ms"]
                for d in lines if isinstance(d.get("msg"), dict)
                and d["msg"].get("type") == "computer.commands"
                for u in d["msg"].get("updates", []) if "input_video_capture_ntp_ms" in u]
    if stamps:
        offset, clock = sorted(stamps)[len(stamps) // 2], "telemetry"
    elif captures:
        offset, clock = max(captures) + 300, "estimated"
    else:
        offset, clock = None, "none"

    picture = None
    ids, checks = {}, {}
    notes = [0]
    steps, expect = [], {}
    pending_results = []  # renamed ids answered since the last step
    last_at = None
    batch = 0
    skipped_ids = set()

    def rename(cid):
        if cid not in ids:
            ids[cid] = "c%d" % (len(ids) + 1)
        return ids[cid]

    def scrub_command(cmd):
        cmd = dict(cmd)
        kind = cmd.get("type")
        if kind == "computer.text" and isinstance(cmd.get("text"), str):
            cmd["text"] = neutral(cmd["text"])
        if kind == "computer.ink" and "text" in cmd:
            notes[0] += 1
            cmd["text"] = "note %d" % notes[0]
        if kind == "computer.confirm" and "action" in cmd:
            cmd["action"] = "the action"
        return cmd

    for d in lines:
        m, at = d.get("msg"), d.get("at_ms", 0)
        if d.get("dir") == "context" and isinstance(m, str):
            found = re.search(r"Screen (\d+)\s*[×x]\s*(\d+)", m)
            if found:
                picture = [int(found.group(1)), int(found.group(2))]
            continue
        if not isinstance(m, dict) or at < a.from_ms or at > a.to_ms:
            continue
        kind = m.get("type")
        if d.get("dir") == "out" and kind == "computer.command.results":
            for r in m.get("results", []):
                cid = r.get("command_id")
                if cid in ids:
                    pending_results.append(ids[cid])
                    last_at = max(last_at or 0, at)
                    if r.get("status") == "failed" and r.get("code") == "invalid_command":
                        expect[ids[cid]] = "failed/invalid_command"
            continue
        if d.get("dir") != "in":
            continue
        if kind == "computer.commands":
            updates = []
            for u in m.get("updates", []):
                cid = u.get("command_id")
                ctype = (u.get("command") or u.get("preview") or {}).get("type") or u.get("command_type")
                if a.skip_ink and (ctype == "computer.ink" or cid in skipped_ids):
                    skipped_ids.add(cid)
                    continue
                u = dict(u)
                u["command_id"] = rename(cid)
                capture = u.pop("input_video_capture_ntp_ms", None)
                if capture is not None and offset is not None:
                    u["capture_age_ms"] = max(0, offset + at - capture)
                if "command" in u:
                    u["command"] = scrub_command(u["command"])
                if "preview" in u and isinstance(u["preview"], dict):
                    u["preview"] = scrub_command(u["preview"])
                if u.get("op") == "delta" and u.get("field") == "text":
                    u["append"] = neutral(u["append"]) if isinstance(u.get("append"), str) else ""
                updates.append(u)
            if not updates:
                continue
            batch += 1
            message = {"type": "computer.commands", "batch_seq": batch, "updates": updates}
        elif kind in ("computer.safety.started", "computer.safety.finished"):
            cid = m.get("check_id")
            checks.setdefault(cid, "check%d" % (len(checks) + 1))
            message = {"type": kind, "check_id": checks[cid]}
            if "outcome" in m:
                message["outcome"] = m["outcome"]
        else:
            continue
        delay = 0 if last_at is None else max(0, min(at - last_at, a.max_delay_ms))
        steps.append({"after": pending_results, "delay_ms": delay, "server": message})
        pending_results = []
        last_at = at

    if picture is None:
        sys.exit("the recording's context names no picture size")
    scenario = {
        "name": a.name,
        "about": a.about,
        "source": "a recorded session, scrubbed by dev/replay/scrub.py",
        "picture": picture,
        "capture_clock": clock,
        "steps": steps,
        "expect": expect,
    }
    with open(a.out, "w", encoding="utf-8") as f:
        json.dump(scenario, f, indent=1, ensure_ascii=False)
        f.write("\n")
    kinds = {}
    for s in steps:
        for u in s["server"].get("updates", []):
            if u.get("op") == "ready":
                k = u["command"].get("type")
                kinds[k] = kinds.get(k, 0) + 1
    print("%s: %d steps, picture %s, commands %s" % (a.out, len(steps), picture, kinds))


main()
