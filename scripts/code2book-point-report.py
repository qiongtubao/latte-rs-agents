#!/usr/bin/env python3
"""Render a local reading aid from one article journal and its published receipt."""
import argparse
import hashlib
from html import escape
import json
from pathlib import Path

POINTS = {"arguments": ("传入了什么", "example_reason"),
          "dispatch": ("谁决定调用备用函数", "explanation"),
          "result": ("结果怎样交回", "example_result")}
STATUS = {"supported": "有据可查", "conflict": "存在冲突", "uncertain": "证据不足",
          "unverified": "引文待核对"}


def render(journal, receipt):
    material = draft = report = None
    with journal.open(encoding="utf-8") as stream:
        for line in stream:
            row = json.loads(line)
            if row["type"] != "step":
                continue
            if row["step_id"] == "evidence":
                material = json.loads(row["output"])
                draft = report = None
            if row["step_id"] == "write":
                draft = json.loads(row["output"])
                report = None
            if row["step_id"] == "points" and row["output"]:
                report = json.loads(row["output"])
    saved = json.loads(receipt.read_text(encoding="utf-8"))
    checks = saved["_blocks"].get("point_checks", {})
    if not (material and draft and report and checks.get("packet_id")
            and checks["packet_id"] == report.get("packet_id")
            and saved["_write_inputs"] == material["_write_inputs"]):
        raise ValueError("缺少知识点记录或稿件版本不匹配")
    # Match the engine's compact JSON in the original plan key order.
    points = {k: dict(v, text=draft[v["field"]]) for k, v in material["point_plan"].items()}
    wire = json.dumps(["call-points-v1", material["revision"], points],
                      ensure_ascii=False, separators=(",", ":")).encode()
    if hashlib.sha256(wire).hexdigest()[:20] != checks["packet_id"]:
        raise ValueError("日志中的证据或待核文字已变化")
    cards = []
    for key, (title, field) in POINTS.items():
        plan, check = material["point_plan"][key], checks[key]
        text = saved[field]
        if plan["field"] != field or check["field"] != field or text != draft[field]:
            raise ValueError(f"{field} 字段或版本不一致")
        quote = check.get("quote")
        body = escape(text)
        if quote:
            if text.count(quote) != 1:
                raise ValueError(f"{field} 引文无法定位")
            body = body.replace(escape(quote), "<mark>" + escape(quote) + "</mark>")
        sources = "".join(
            f'<p>{escape(item["file"])} · 第 {int(item["line"])} 行</p>'
            f'<pre>{escape(item["code"])}</pre>' for item in plan["evidence"])
        status = STATUS[check["status"]]
        why = escape(check.get("why", "未能核实该项，请直接对照原文和源码。"))
        cards.append(f'''<article><small>{escape(field)}</small>
<h2>{title}</h2><p>{body}</p><details open><summary>核对源码</summary>{sources}</details>
<details><summary>查看模型判断</summary><p><strong>{status}</strong>　{why}</p></details></article>''')
    return f'''<!doctype html><html lang="zh-CN"><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1"><title>文章知识点复核</title>
<style>
body{{margin:36px auto;padding:0 5%;max-width:760px;background:#f6f5ee;color:#153039;
font:17px/1.8 system-ui;overflow-wrap:anywhere}}h1,h2{{line-height:1.35}}
article{{background:white;padding:22px 5%;border-radius:12px;margin:20px auto}}
summary,small,strong{{color:#046452}}summary{{cursor:pointer;font-weight:bold}}
details{{border-top:1px solid #dfe7df;padding:10px 0}}details p{{font-size:15px}}
mark{{background:#ffebaf;color:inherit}}pre{{background:#e8f1ed;white-space:pre-wrap;
padding:10px;font-size:15px}}
</style><small>CODE2BOOK　/　源码版本 {escape(material["revision"][:12])}</small>
<h1>{escape(material["title"])}</h1>
<p>先对照源码判断高亮原句，再展开模型意见。高亮表示引文位置。此页不改变发布状态。</p>
{''.join(cards)}<small>{escape(journal.stem)}</small></html>'''


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("journal", type=Path)
    parser.add_argument("receipt", type=Path)
    args = parser.parse_args()
    try:
        print(render(args.journal, args.receipt))
    except (OSError, ValueError, KeyError, TypeError, AttributeError) as err:
        parser.error(str(err))
