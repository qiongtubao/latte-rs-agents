#!/usr/bin/env python3
"""Read article JSONL journals offline. Report observations, never assign blame."""
import argparse
import json
from pathlib import Path
import re
import sys


def obj(raw):
    if not isinstance(raw, str):
        return {}
    raw = raw.strip()
    if raw.startswith("```json") and raw.endswith("```"):
        raw = raw[7:-3]
    try:
        value = json.loads(raw)
    except ValueError:
        return {}
    return value if isinstance(value, dict) else {}


def field(draft, key):
    group, dot, name = key.partition(".")
    value = draft.get(group)
    if dot:
        if group == "notes" and isinstance(value, list):
            value = next((r.get("text") for r in value if isinstance(r, dict)
                          and str(r.get("line")) == name), None)
        elif isinstance(value, dict):
            value = value.get(name)
        else:
            return ""
    return value if isinstance(value, str) else ""


def replay(path):
    events, findings, history = [], [], []
    draft, pending, revision = {}, None, None
    with path.open(encoding="utf-8") as stream:
        for number, line in enumerate(stream, 1):
            row = json.loads(line)
            if not isinstance(row, dict):
                raise ValueError(f"line {number} is not an object")
            kind = row.get("type")
            step, text = row.get("step_id"), row.get("output", "")
            if kind == "meta" and row.get("workflow_name") != "code2book_write_article":
                raise ValueError("not a code2book article journal")
            if kind == "failure":
                events.append(dict(line=number, event="step_failure", step=step,
                                   reason=row.get("reason", "")[:240]))
            if kind == "draft_batch":
                batch = obj(row["receipt"]["response"])
                history.append((number, f"batch[{row['index']}]", batch))
            if kind != "step":
                continue
            if step == "evidence":
                revision = obj(text).get("revision")
                draft, pending, history = {}, None, []
            elif step == "write":
                new = obj(text)
                if not new:
                    raise ValueError(f"cannot decode write at line {number}")
                if pending is not None:
                    for key in sorted(set(draft) | set(new)):
                        if draft.get(key) == new.get(key):
                            continue
                        targets = pending["targets"]
                        events.append(dict(line=number, event="repair_change", field=key,
                                           review=pending["line"], listed=any(
                                               t.split(".", 1)[0] == key for t in targets)))
                    for item in pending["items"]:
                        after = field(new, item["field"])
                        if item["quote"]:
                            item["quote_retained"] = item["quote"] in after
                        item["new_line_mentions"] = sorted(lines(after) - lines(field(draft, item["field"])))
                        item["also_in_advice"] = sorted(set(item["new_line_mentions"]) & lines(item["advice"]))
                    pending = None
                draft = new
                history.append((number, "write", draft))
            elif step in ("check", "review") and text.startswith("VERDICT: REJECT"):
                target = re.search(r"^TARGETS:\s*(\[.*\])\s*$", text, re.M)
                targets = json.loads(target[1]) if target else []
                pending = dict(line=number, step=step, targets=targets, items=[])
                findings.append(pending)
                for key, tag, body in re.findall(r"^([^\n：]+)：\[(FACT|GAP)\](.*)$", text, re.M):
                    quote = re.match(r"「([^」]+)」", body) if tag == "FACT" else None
                    literal = quote[1] if quote else ""
                    first = next((dict(line=n, step=s) for n, s, d in history
                                  if literal and literal in field(d, key)), None)
                    pending["items"].append(dict(field=key, category=tag, quote=literal,
                        first_seen=first, advice=body.partition("。建议：")[2]))
            elif step == "review" and text.startswith("VERDICT: PASS"):
                events.append(dict(line=number, event="review_pass"))
            elif step == "publish":
                events.append(dict(line=number, event="publish_step"))
    return dict(run=path.stem, revision=revision, rejections=findings, events=events)


def lines(text):
    return {int(a or b) for a, b in re.findall(r"(?:第\s*)?([0-9]+)\s*行|\bL([0-9]+)\b", text)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("journals", nargs="+", type=Path)
    args = parser.parse_args()
    failed = False
    for path in args.journals:
        try:
            print(json.dumps(replay(path), ensure_ascii=False))
        except (OSError, ValueError, KeyError, TypeError, AttributeError) as err:
            print(f"{path}: {err}", file=sys.stderr)
            failed = True
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
