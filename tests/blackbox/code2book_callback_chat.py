"""Run after cargo build -p latte-agent-cli. No remote model or user book required."""
import argparse
import hashlib
import json
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from code2book_chat_e2e import call_chat, config

ROOT = Path(__file__).resolve().parents[2]
QUESTION = "这个返回值由谁决定？"
LOCAL = "这个函数的返回值是多少？"
PARKED = "怎样观察其他函数的返回值？"
ANSWER = "函数体直接返回整数六十四。"
REVISION = "调用者得到的返回值是整数六十四。"


BAD_CLAIM = "第二次调用会返回整数零"
FIXED_CLAIM = "再次调用仍得到六十四。"
OTHER_RECAP = "还可以观察其他不带参数的调用。"
NEW_OPENING = "不传参数调用 alloc()，调用方会拿到哪个整数？"


class Writer(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, prompt):
        page = self.server.page
        if "分段语义审核" in prompt or "合稿覆盖审核" in prompt:
            assert "写给第一次读这段代码的人" not in prompt
            assert self.server.sections and page == "one"
            def verdict(step, premise, result):
                return dict(step=step, label="pass", premise=premise, result=result, reason="原文解释了调用和常量返回。")
            if "合稿覆盖审核" in prompt:
                self.server.audits.append("merged")
                assert REVISION in prompt and "再次调用会发生变化吗" not in prompt
                if getattr(self.server, "uncertain", False):
                    return dict(rows=[dict(step=i, label="unsure", premise="", result="", reason="当前引文缺少必要条件。") for i in [1,2]])
                if self.server.audits.count("merged") == 1:
                    return dict(rows=[verdict(1,"调用不需要参数的函数",REVISION),
                                      dict(step=2, label="revise", premise="", result="", reason="合稿遗漏了再次调用时的结果。")])
                assert FIXED_CLAIM in prompt
                return dict(rows=[verdict(1,"调用不需要参数的函数",REVISION),
                                  verdict(2,"调用不需要参数的函数",FIXED_CLAIM)])
            step = 1 if "第 1 段" in prompt else 2
            self.server.audits.append(step)
            if step == 2 and self.server.audits.count(2) == 1:
                assert "返回值会变成零" in prompt
                return dict(rows=[dict(step=2, label="revise", premise="", result="返回值会变成零",
                                       reason="源码返回常量，不能推断第二次返回零。")])
            return dict(rows=[verdict(step,"调用这个无参函数时",
                                      "调用者拿到常量六十四" if step == 1 else "再次执行仍返回同一个常量")])
        if "独立比较同一字段" in prompt:
            assert "写给第一次读这段代码的人" not in prompt
            assert self.server.choice
            self.server.comparisons += 1
            text = self.server.messages[-1]["content"]
            if isinstance(text, list):
                text = "".join(chunk.get("text", "") for chunk in text)
            pair, _ = json.JSONDecoder().raw_decode(text.split("VERDICT: PASS\n", 1)[1])
            if pair["field"] == "whole_article":
                assert all(ANSWER in pair[k] and "小结与自检" in pair[k] for k in ("A", "B"))
                assert all("_approval" not in pair[k] for k in ("A", "B"))
                win = "A" if NEW_OPENING in pair["A"] else "B"
                if self.server.choice.startswith("mixed"):
                    other = "B" if win == "A" else "A"
                    initial = OTHER_RECAP in pair[win]
                    for side in ("A", "B"):
                        assert pair["anchors"][f"@{side}1"] in pair[side].splitlines()[1]
                    return dict(pair_id=pair["pair_id"], accuracy="Tie", concision="Tie", redundant_quote="",
                                clarity=win, teaching=other if initial or self.server.choice == "mixed_keep" else "Tie",
                                paragraph_a=pair["paragraphs"]["A"]["introduction"],
                                paragraph_b=pair["paragraphs"]["B"]["introduction"], quote_a="@A1", quote_b="@B1",
                                reason="开头更明确，小结另行核对。")
                return dict(pair_id=pair["pair_id"], accuracy="Tie", concision="Tie", redundant_quote="", teaching="Tie",
                            paragraph_a="", paragraph_b="", clarity=win if self.server.choice == "better" else "Tie",
                            quote_a=pair["A"].splitlines()[1], quote_b=pair["B"].splitlines()[1],
                            reason="开头明确了返回值由谁接收。")
            assert pair["field"] == "introduction" and "introduction" not in pair["context"]
            assert "suggestion" not in pair and "candidate" not in pair
            winner = "A" if pair["A"] == NEW_OPENING else "B"
            assert pair[winner] == NEW_OPENING
            loser = "B" if winner == "A" else "A"
            return dict(pair_id=pair["pair_id"], quote_a=pair["A"], quote_b=pair["B"],
                        accuracy="Tie", paragraph_a="", paragraph_b="", clarity="Tie" if self.server.choice == "tie" else winner,
                        redundant_quote=pair[winner] if self.server.choice == "worse" else "",
                        concision=loser if self.server.choice == "worse" else "Tie",
                        teaching="Tie", reason="提问明确了调用方拿到的值是整数。")
        if "只修订待修字段" in prompt and page == "two":
            assert "写给第一次读这段代码的人" in prompt
            assert "s2" in prompt and BAD_CLAIM in prompt, prompt[-800:]
            self.server.repaired += 1
            return dict(changes=[dict(target="example_reason", value=dict(s2=FIXED_CLAIM))])
        if "只修订待修字段" in prompt:
            assert "写给第一次读这段代码的人" in prompt
            assert self.server.choice and page == "three"
            return dict(changes=[dict(target="introduction", value=NEW_OPENING)])
        if "完稿追问复核" in prompt:
            assert "写给第一次读这段代码的人" not in prompt
            assert page == "one" and all(q in prompt for q in (QUESTION, LOCAL, PARKED))
            self.server.triage += 1
            if self.server.triage == 1:
                return dict(decisions=[dict(answer=ANSWER)])  # omit two questions
            if self.server.triage == 2:
                assert "逐项回答全部" in prompt
            extra = FIXED_CLAIM if self.server.triage == 3 else ""
            return dict(explanation=REVISION + ANSWER + extra,
                        decisions=[dict(answer=REVISION), dict(target=None), dict(target="three")])
        if page == "two":
            assert QUESTION not in prompt
        if "独立盲读" in prompt:
            assert "写给第一次读这段代码的人" not in prompt
            if getattr(self.server,"reader_plan",False):
                assert "结果依赖外部状态吗？" not in prompt
                assert "能从返回语句说明结果的来源。" not in prompt
                assert "reader_terms" not in prompt and "先修测试私有理由" not in prompt
            assert "_reading_memory" not in prompt and "earlier_lessons" not in prompt
            assert "段落目标" not in prompt
            assert "再次调用会发生变化吗？" in prompt
            for private in ["仍然得到相同的整数六十四", "int alloc(void)", "callback_ctx", PARKED, "followups"]:
                assert private not in prompt, private
            assert "reading_goal" not in prompt and "换一个与示例不同" in prompt
            transfer = dict(judgment="open", observation="查看函数入口计数", case="只看调用次数变多", reasoning="返回的是常量，无法据此确定调用次数。",
                            quote="直接返回固定的整数六十四")
            self.server.readers.append(page)
            if page == "two":
                questions=[] if self.server.repaired else [
                    dict(quote="直接返回固定的整数六十四",question="数值固定吗？"),
                    dict(quote=BAD_CLAIM,question="为什么再次调用就改变了？")]
                return dict(transfer=transfer, prediction="再次调用也返回六十四", reason="从固定数值推出", questions=questions)
            return dict(transfer=transfer, prediction="再次调用也返回六十四", reason="函数体直接返回固定数值",
                        questions=[dict(quote="直接返回整数六十四", question="结果依赖外部状态吗？"),
                                   dict(quote="原文没有的句子", question="虚构的疑问会传递吗？")])
        if "用只写过简单程序的读者视角审读" in prompt or "审阅开场" in prompt or "核查 target 从 before" in prompt:
            assert "段落目标复核" in prompt and "目录学习目标" in prompt
            assert "盲读记录" in prompt and "再次调用也返回六十四" in prompt
            assert "transfer_check" in prompt and "review_needed" in prompt and "只看调用次数变多" in prompt
            visible=prompt.replace(chr(92)+'"', '"')
            if getattr(self.server,"reader_plan",False):
                visible=re.sub(r'"reader_handoff"\s*:\s*\[[^]]*\]',"",visible)
            assert ("结果依赖外部状态吗？" in visible) == (page != "two")
            assert "虚构的疑问" not in prompt
            if page == "two" and not self.server.repaired:
                if "盲读定点复核" not in prompt:
                    self.server.missed += 1
                    return dict(summary="函数返回值是多少？", findings=[], advisories=[])
                self.server.challenged += 1
                assert "示例推演" in prompt and "数值固定吗？" in prompt
                text = prompt.replace(chr(92) + '"', '"')
                code = re.search(r'"(@[0-9a-f]+)"\s*:\s*"code:L1"', text)
                assert code and BAD_CLAIM in prompt, text[-1500:]
                return dict(summary="重复调用会改变结果吗？", advisories=[], findings=[
                    dict(target="example_reason", kind="FACT", quote=BAD_CLAIM,
                         evidence=code[1], impact="常量返回值不因次数改变", suggestion="修正第二次调用的结果")])
            self.server.reviews += 1
            advice = []
            if page == "three" and not self.server.choice:
                assert QUESTION in prompt and "单独核对跨篇追问" in prompt
                advice.append(dict(target="introduction", quote="调用 alloc() 时会得到多少",
                                   evidence_ids=[], suggestion="提问时明确谁收到返回值。"))
            return dict(summary="函数返回值是多少？", findings=[], advisories=advice)
        if "篇内分步写作" in prompt:
            assert "写给第一次读这段代码的人" in prompt
            assert self.server.sections and page == "one"
            step = 1 if "篇内分步写作 1/2" in prompt else 2
            assert ("返回结果是否变化" in prompt) == (step == 2)
            assert "调用者拿到常量六十四" not in prompt
            self.server.section_calls.append(step)
            quote = "int alloc(void) { return 64; }"
            if step == 2 and self.server.section_calls.count(2) == 1:
                quote = "return 0;"
            if step == 2 and self.server.section_calls.count(2) == 2:
                return dict(step=step,line=1,quote=quote,condition="调用这个无参函数时",
                            explanation="再次执行时返回值会变成零。")
            if step == 2 and self.server.section_calls.count(2) == 3:
                assert "不能推断第二次返回零" in prompt
            return dict(step=step,line=1,quote=quote,condition="调用这个无参函数时",
                        explanation="调用者拿到常量六十四。" if step == 1 else "再次执行仍返回同一个常量。")
        if "逐行解释固定版本" in prompt:
            assert "段落目标" not in prompt
            result = dict(notes=[dict(line=1, text="直接返回整数常量六十四")])
            if page == "one":
                result["reader_questions"] = [LOCAL]
            return result
        if "本批只写一个可复现" in prompt:
            assert "写给第一次读这段代码的人" in prompt
            assert "开场规划" in prompt and "resolve_in" in prompt
            assert "段落目标 · 示例" in prompt and "段落目标 · 讲解" not in prompt
            assert "reading_goal" in prompt and "换一个与示例不同" not in prompt
            result = dict(example_input="调用不需要参数的函数 alloc()",
                        example_reason="函数体直接返回固定的整数六十四。",
                        example_result="调用者得到整数六十四。")
            if page == "two":
                result["example_reason"] += BAD_CLAIM + "。"
            if page == "one":
                result["reader_questions"] = [LOCAL, PARKED]  # repeated question
            return result
        if "只写入门文章的开场" in prompt or "只写开场" in prompt:
            assert "写给第一次读这段代码的人" in prompt
            assert "teaching_plan" in prompt and f"{page}#claim" in prompt
            assert "source_inventory" in prompt and "a.c:1" in prompt
            if page=="two":
                assert "one#claim" in prompt and "point_ids" in prompt
            if self.server.memory != "enabled":
                assert "earlier_lessons" not in prompt
            elif page == "three" and not self.server.choice:
                assert "earlier_lessons" in prompt and "读懂返回值one" in prompt, prompt
                self.server.bridges += 1
            assert "开场规划" in prompt and "resolve_in" in prompt
            assert "段落目标 · 开场" in prompt and "小结：" in prompt
            assert "reading_goal" in prompt and "换一个与示例不同" not in prompt
            return dict(introduction=NEW_OPENING if self.server.choice else "调用 alloc() 时会得到多少？",
                        recap=OTHER_RECAP if (self.server.choice or "").startswith("mixed") else ANSWER)
        if getattr(self.server,"reader_plan",False) and page in ("two","three"):
            assert "承接前文读者疑问" in prompt and "结果依赖外部状态吗？" in prompt, prompt[-900:]
            for k,items in self.server.checks.items():
                assert (items[f"{k}#claim"]["question"] in prompt)==(k==page)
            if self.server.memory=="absent":
                assert ("初学者术语提示" in prompt)==(page=="two")
                assert "先修测试私有理由" not in prompt
            self.server.handoffs.add(page)
        if page == "one" and getattr(self.server, "sections", False):
            if "merged" in self.server.audits:
                assert "合稿遗漏了再次调用时的结果" in prompt
            assert "篇内合稿" in prompt and "调用者拿到常量六十四" in prompt and "再次执行仍返回同一个常量" in prompt
        assert "段落目标 · 讲解" in prompt
        assert "本批只写本篇术语" in prompt or "本批只写术语" in prompt
        body = dict(terms={"返回值": "交给调用方的计算结果"}, explanation=ANSWER,
                    self_check="再次调用会发生变化吗？", answer="仍然得到相同的整数六十四。")
        if page == "one":
            assert LOCAL in prompt and PARKED in prompt
            if "merged" in getattr(self.server, "audits", []):
                body["explanation"] += FIXED_CLAIM
            body["followups"] = [dict(target="three", question=QUESTION)]
        if page == "three":
            assert QUESTION in prompt
            self.server.attempts += 1
            # Deliberately omit the callback until validation asks for it.
            if "请逐字回扣" in prompt:
                body["explanation"] = QUESTION + ANSWER
        return body

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.messages = request["messages"]
        result = self.reply(json.dumps(self.server.messages, ensure_ascii=False))
        message = dict(role="assistant", content=json.dumps(result, ensure_ascii=False))
        data = json.dumps(dict(
            id="test", object="chat.completion", created=0, model="deepseek-v4-flash",
            choices=[dict(index=0, message=message, finish_reason="stop")],
            usage=dict(prompt_tokens=5, completion_tokens=8, total_tokens=13)
        )).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def run(tmp, server):
    home = tmp / "home"
    shutil.copytree(ROOT / "config/workflows", home / "workflows.d")
    models = tmp / "models.toml"
    models.write_text(config(server.server_port))
    (tmp / "agents.toml").write_text("".join(
        f'[roles.{role}]\nid="{role}"\nname="{role}"\ncategory="planning"\n'
        'model_tier="standard"\nmodel_chain=["deepseek-v4-flash"]\ntools=["read"]\n'
        for role in ["manager", "tech_writer", "reviewer", "advisor"]
    ))
    cwd = tmp / "checkout"
    cwd.mkdir()

    def git(*args):
        return subprocess.check_output(["git", *args], cwd=cwd, text=True).strip()

    git("init", "-q")
    (cwd / "a.c").write_text("int alloc(void) { return 64; }\n")
    git("add", "a.c")
    git("-c", "user.name=Demo", "-c", "user.email=test@example.invalid", "commit", "-qm", "demo")
    dest = cwd / ".latte/code2book/book"
    dest.mkdir(parents=True)
    keys = ["one", "two", "three"]
    articles = []
    for i, key in enumerate(keys):
        deps = keys[max(0, i-1):i]
        articles.append(dict(key=key, title="读懂返回值" + key, question="函数返回多少？",
                             after=deps, write_after=deps,
                             source=dict(path="a.c", symbol="alloc", start=1, end=1)))
    if getattr(server, "sections", False):
        server.section_calls = []
        server.audits = []
        articles[0]["question"] = "函数返回多少；再次调用时返回结果是否变化？"
    chapter = dict(key="ch", title="入口", goal="验证返回值", articles=articles)
    part = dict(title="函数", goal="理解调用", chapters=[chapter])
    book = dict(schema_version=1, revision=git("rev-parse", "HEAD"), format="both",
                review_sources={}, outline=dict(title="返回值", promise="阅读返回值", parts=[part]))
    (dest / "outline.json").write_text(json.dumps(book, ensure_ascii=False))
    memory = cwd / ".latte/memory.toml"
    db = tmp / "memory.sqlite"
    if server.memory == "broken":
        db = tmp / "absent/memory.sqlite"
    if server.memory != "absent":
        memory.write_text("" if server.memory == "empty" else
                          f'[backend]\ntype="sqlite"\npath="{db}"\n')
    env = dict(os.environ, LATTE_HOME=str(home), LATTE_BOOK_MEMORY_AUTO="1")
    env.pop("LATTE_AGENT_MEMORY_CONFIG", None)
    server.bridges = 0
    server.attempts = server.triage = 0
    server.readers = []
    server.choice = None
    server.comparisons = server.reviews = 0
    server.missed = server.challenged = 0
    server.repaired = 0
    for page in keys:
        server.page = page
        if getattr(server, "uncertain", False):
            result = call_chat(ROOT / "target/debug/latte-agent", cwd, models, env,
                               f"/book-write book/ch/{page}", expect_failure=True)
            assert "需要人工复核，未发布" in result and server.audits == [1,2,2,"merged"], result[-900:]
            assert not (dest / f"published/ch/{page}.json").exists()
            assert not (cwd / f"docs/books/book/chapters/ch/{page}.md").exists()
            return
        result = call_chat(ROOT / "target/debug/latte-agent", cwd, models, env, f"/book-write book/ch/{page}")
        assert (dest / f"published/ch/{page}.json").exists(), result[-900:]
        record=json.loads((dest / f"published/ch/{page}.json").read_text())["_blocks"]["teaching"]
        assert len(record["inventory_hash"])==64
        if page == "one" and getattr(server, "sections", False):
            assert result.count("delegate reviewer: 分段语义审核") == 3
            assert result.count("delegate reviewer: 合稿覆盖审核") == 2
            assert server.section_calls == [1,2,2,2], server.section_calls
            assert server.audits == [1,2,2,"merged","merged"], server.audits
        read=record["blind_read"]
        if page=="one" and getattr(server,"reader_plan",False):
            # Seed a confirmed assignment before either target has been written.
            goals=[[f"book/ch/{a['key']}",a["title"],a["question"]] for a in articles[1:]]
            scope=[book["revision"],"book/ch/one",read,0,goals]
            digest=hashlib.sha256(json.dumps(scope,ensure_ascii=False,separators=(",",":")).encode()).hexdigest()
            plan=dest/"reader-plans/ch/one/0.json"
            plan.parent.mkdir(parents=True)
            seed=dict(scope=digest,targets=["two","three"],answers={})
            server.checks={}
            if server.memory=="absent":
                first=json.loads((dest/"published/ch/one.json").read_text())
                prior=dict(one=dict(title=articles[0]["title"],terms=first["terms"],recap=first["recap"]))
                later=dict(three=dict(title=articles[2]["title"],goal=articles[2]["question"]))
                data=dict(title=articles[1]["title"],goal=articles[1]["question"],prior=prior,pending={},later=later)
                stamp=hashlib.sha256(json.dumps([book["revision"],"book/ch/two",data],ensure_ascii=False,separators=(",",":")).encode()).hexdigest()
                file=dest/"reader-readiness/ch/two.json"
                file.parent.mkdir(parents=True)
                advice=dict(question="函数会交回什么？",items=[dict(term="返回值",action="recall",article="one",reason="先修测试私有理由")])
                file.write_text(json.dumps(dict(stamp=stamp,model="tester",advice=advice)))
                goal="函数返回多少？"
                checks={f"{k}#claim":dict(target=k,goal=goal,test=goal) for k in sorted(seed["targets"])}
                packet=dict(question="结果依赖外部状态吗？",checks=checks)
                source=hashlib.sha256(json.dumps(packet,ensure_ascii=False,separators=(",",":")).encode()).hexdigest()
                for k,q in zip(seed["targets"],["返回值来自哪条语句？","重复调用会改变结果吗？"]):
                    server.checks[k]={f"{k}#claim":dict(question=q,criterion="能从返回语句说明结果的来源。",basis=goal)}
                seed["breakdown"]=dict(model="tester",source=source,tasks=server.checks)
            plan.write_text(json.dumps(seed,ensure_ascii=False))
            server.handoffs=set()
        if page!="one" and getattr(server,"reader_plan",False):
            expected={"from":"one","question":"结果依赖外部状态吗？","scope":"函数返回多少？"}
            if server.checks:
                expected["checks"]=server.checks[page]
            assert record["reader_handoff"]==[expected]
            if server.memory=="absent":
                assert record.get("reader_terms")==([dict(term="返回值",action="recall")] if page=="two" else None)
        assert read["prediction"]=="再次调用也返回六十四"
        assert read["transfer_check"]["status"]=="review_needed"
        assert "虚构的疑问" not in str(read)
        assert bool(read["questions"])==(page!="two")
        assert record["points"][0]["id"]==page+"#claim"
        assert record["points"][0]["content_sha256"]==hashlib.sha256(ANSWER.encode()).hexdigest()
        prior=keys[keys.index(page)-1] if page!="one" else None
        assert set(record["supplied"])==({prior} if prior else set())
        if prior:
            assert record["supplied"][prior]["point"]==prior+"#claim"
    if getattr(server,"reader_plan",False):
        assert server.handoffs=={"two","three"}
    if server.memory == "enabled":
        assert server.bridges == 1
        with sqlite3.connect(db) as store:
            records = dict(store.execute("SELECT id,body FROM memories"))
        assert set(records) == set(keys)
        assert all(ANSWER in body and "已核验" in body for body in records.values())
        state = dest / "memory.json"
        before = state.stat().st_mtime_ns
        result = call_chat(ROOT / "target/debug/latte-agent", cwd, models, env, "/book-read book sync")
        assert '"receipt":"unchanged"' in result and state.stat().st_mtime_ns == before
    else:
        assert not db.exists() and not (dest / "memory.json").exists()
        if server.memory != "broken":
            assert not (dest / "memory.lock").exists()
    assert server.attempts == 2
    assert server.triage == (3 if getattr(server,"sections",False) else 2)
    assert server.missed == server.challenged == 1, (server.missed, server.challenged)
    assert server.readers == ["one", "two", "two", "three"]
    assert server.repaired == 1
    repaired = json.loads((dest / "published/ch/two.json").read_text())
    assert repaired["example_reason"] == "函数体直接返回固定的整数六十四。" + FIXED_CLAIM
    journals = (cwd / ".latte/workflow-runs").glob("wf-code2book_write_article-*.jsonl")
    replay = subprocess.check_output(
        [sys.executable, ROOT / "scripts/code2book-review-replay.py", *journals], text=True)
    records = [json.loads(row) for row in replay.splitlines()]
    repaired_run, = [r for r in records if r["rejections"]]
    issue, = repaired_run["rejections"][0]["items"]
    assert issue["first_seen"]["step"].startswith("batch[") and issue["quote"] == BAD_CLAIM
    assert not issue["quote_retained"] and not issue["new_line_mentions"]
    edits = [e for e in repaired_run["events"] if e["event"] == "repair_change"]
    assert [e["field"] for e in edits] == ["example_reason"] and edits[0]["listed"]
    source = json.loads((dest / "published/ch/one.json").read_text())
    assert [f["question"] for f in source["followups"]] == [LOCAL, PARKED, QUESTION]
    assert source["followups"][0]["answer"] == REVISION
    pages = cwd / "docs/books/book/chapters/ch"
    for ext in ["md", "html"]:
        first, middle, last = [(pages / f"{key}.{ext}").read_text() for key in keys]
        assert REVISION in first and LOCAL not in first and PARKED not in first
        assert QUESTION in first and "《读懂返回值three》" in first
        assert QUESTION not in middle
        assert last.count(QUESTION) == 1 and QUESTION + ANSWER in last
    receipt = json.loads((dest / "published/ch/three.json").read_text())
    assert receipt["_blocks"]["callbacks"]["incoming"][0]["origin"] == "one"
    assert server.comparisons == 0
    advice = dest / "advisories/ch/three.json"
    suggestion = json.loads(advice.read_text())["entries"][0]["id"]
    files = [advice, dest / "published/ch/three.json", pages / "three.md", pages / "three.html"]
    original = [f.read_bytes() for f in files]
    for choice in ["tie", "worse", "better"]:
        server.choice = choice
        result = call_chat(ROOT / "target/debug/latte-agent", cwd, models, env,
                           f"/book-write --polish {suggestion} book/ch/three")
        if choice == "better":
            assert "改善了清晰度" in result, result[-900:]
            assert all(NEW_OPENING in f.read_text() for f in files[1:])
        else:
            assert "已保留原稿" in result, result[-900:]
            assert original == [f.read_bytes() for f in files]
    assert server.comparisons == 3

    def write(args, fail=False):
        return call_chat(ROOT / "target/debug/latte-agent", cwd, models, env,
                         f"/book-write {args} book/ch/three", expect_failure=fail)

    history = dest / "history/ch/three"
    version, = history.glob("*.json")
    assert version.stem in write("--history")
    write("--show " + version.stem)
    assert (pages / f"three.version-{version.stem}.md").read_bytes() == original[2]
    edited = [f.read_bytes() for f in files]
    assert edited != original
    snapshot = version.read_bytes()
    version.write_bytes(snapshot + b" ")
    assert "历史版本内容已变化" in write("--restore " + version.stem, True)
    version.write_bytes(snapshot)
    stale = json.loads(snapshot)
    stale["receipt"] = json.dumps(dict(json.loads(stale["receipt"]), _write_inputs="obsolete"))
    raw = json.dumps(stale).encode()
    obsolete = history / (hashlib.sha256(raw).hexdigest() + ".json")
    obsolete.write_bytes(raw)
    assert "不能直接恢复" in write("--restore " + obsolete.stem, True)
    obsolete.unlink()
    assert [f.read_bytes() for f in files] == edited
    files[2].write_bytes(b"manual")
    assert "页面已被修改" in write("--restore " + version.stem, True)
    assert files[2].read_bytes() == b"manual"
    files[2].write_bytes(edited[2])
    assert "已恢复历史稿" in write("--restore " + version.stem)
    assert [f.read_bytes() for f in files] == original
    assert len(list(history.glob("*.json"))) == 2
    server.choice = "tie"
    assert "已保留原稿" in write("--force")
    assert [f.read_bytes() for f in files] == original
    for choice in ["mixed_keep", "mixed_accept"]:
        server.choice = choice
        counts = len(server.readers), server.reviews, server.comparisons
        result = write("--force")
        assert (len(server.readers), server.reviews, server.comparisons) == tuple(n+2 for n in counts), result[-1600:]
        if choice == "mixed_keep":
            assert "已保留原稿" in result and [f.read_bytes() for f in files] == original
        else:
            assert "段落合并 introduction改善了清晰度" in result, result[-1200:]
            merged = json.loads(files[1].read_text())
            assert merged["introduction"] == NEW_OPENING and merged["recap"] == ANSWER
            assert merged["explanation"] == receipt["explanation"]
    assert "已恢复历史稿" in write("--restore " + version.stem)
    server.choice = "better"
    assert "整篇重写改善了清晰度" in write("--force")
    assert NEW_OPENING in files[2].read_text()
    assert server.comparisons == 9


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Writer) as server:
        parser = argparse.ArgumentParser()
        parser.add_argument("--memory", choices=("enabled", "empty", "absent", "broken"), default="enabled")
        parser.add_argument("--reader-plan",action="store_true")
        parser.add_argument("--sections",action="store_true")
        parser.add_argument("--uncertain",action="store_true")
        args=parser.parse_args()
        server.uncertain=args.uncertain
        server.sections=args.sections or args.uncertain
        server.memory=args.memory
        server.reader_plan=args.reader_plan
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            run(Path(tmp), server)
        finally:
            server.shutdown()
    if args.uncertain:
        print("PASS: uncertain coverage stops publication")
        sys.exit(0)
    print("PASS: question triage, blind reader isolation, quote checks, sentence repair, offline replay, callback, both formats polish, mixed paragraph trials, rewrite selection and history restore")
