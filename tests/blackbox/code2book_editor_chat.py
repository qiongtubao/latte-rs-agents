"""Offline Chat regression for reader-led grouping of a pinned C operation."""
import json
import os
import shutil
import subprocess
import tempfile
import threading
from http.server import ThreadingHTTPServer
from pathlib import Path

from code2book_callback_chat import ROOT, Writer
from code2book_chat_e2e import call_chat, config


class Editor(Writer):
    def reply(self, prompt):
        if "你是独立的" in prompt and "reference" in prompt:
            content = self.server.messages[-1]["content"]
            card = json.loads(content if isinstance(content, str) else content[0]["text"])
            refs = card["evidence"]
            if "技术审稿人" in prompt:
                assert "sources" in card and "chapter" not in card and "lib.c" in prompt
                key = next(k for k in refs if "return" in refs[k])
            else:
                assert "责任编辑" in prompt and "lib.c" not in prompt and "sources" not in card
                assert "chapter" in card and "previous" in refs and "prerequisite" in refs
                key = "prerequisite"
            return dict(label="clear", field="question", quote=card["question"],
                        reading="我想知道数字会传给谁", reason="给定材料支持交接关系",
                        reference=key, **({} if "sources" in card else {"citation": refs[key][:90]}))
        if "只试读一张目录卡" in prompt:
            assert [m["role"] for m in self.server.messages] == ["system", "user"]
            content = self.server.messages[-1]["content"]
            card = json.loads(content if isinstance(content, str) else content[0]["text"])
            if "只检查标题是否直接给出" in prompt:
                assert set(card) == {"title", "question"}
                return dict(label="revise", field="title", quote=card["title"],
                            reading="我想知道数字会传给谁", reason="没有提前作答，因此不构成障碍。")
            fields = {"question"} if "只检查正文问题中谁做什么" in prompt else {"title", "question", "goal"}
            assert set(card) == fields and "lib.c" not in prompt
            return dict(label="unsure", field="question", quote=card["question"],
                        reading="我想知道数字会传给谁", reason="不知道入口在这里指谁")
        if "从一次真实操作中提炼读者" in prompt:
            self.server.cards += 1
            assert "读者起点" in prompt and "已学目标 {}" in prompt
            return dict(records=[
                dict(record="lesson-1", reader={"from":"base", "goal":"能说出交给下一步的两样东西"}, anchor="recover", title="递出数字时也交出处理办法", text="入口交给下一步哪些参数？"),
                dict(record="lesson-2", reader={"from":"lesson-1", "goal":"能根据符号判断去向"}, anchor="fallback", title="哪些数字需要特殊处理", text="负数和正数分别走哪条路？"),
                dict(record="lesson-3", reader={"from":"lesson-2", "goal":"能预测负数的结果"}, anchor="return", title="负数怎样变成正数", text="传入负三后得到什么数？"),
            ])
        if "你是一名技术书编辑" in prompt:
            self.server.edits += 1
            assert "能预测负数的结果" in prompt
            assert "哪些数字需要特殊处理" in prompt and "lib.c" not in prompt
            return dict(title="一个数字的旅程", promise="预测正负数的结果",
                        part="从输入到返回", goal="根据符号判断去向",
                        chapters=[
                            dict(topics=[dict(question="数字先传给谁？", lessons=[1])],
                                 bridge="输入负三后发生什么？", title="数字交给谁", goal="看懂参数传递"),
                            dict(topics=[dict(question="负数为什么会变成正数？", lessons=[2, 3],
                                              gap="函数可以作为参数吗？")],
                                 bridge="换成正三会怎样？", title="正负数如何处理", goal="预测两种输入的结果")])
        if "设计本批实验" in prompt:
            text = self.server.messages[-1]["content"]
            if isinstance(text, list):
                text = "".join(chunk.get("text", "") for chunk in text)
            items, _ = json.JSONDecoder().raw_decode(text.split("本批文章与证据：", 1)[1].lstrip())
            assert all(item["fixed_by_engine"] is False for item in items)
            assert items[0]["required_fields"] == ["key", "coverage.condition", "coverage.observe"]
            assert "coverage.contrast.observe" in items[1]["required_fields"]
            return dict(articles=[
                dict(key="lesson-1", coverage=dict(condition="传入负三", observe="传入负三与备用函数地址")),
                dict(key="lesson-2", coverage=dict(condition="输入负三", observe="调用备用函数",
                    contrast=dict(condition="输入正三", observe="直接返回正三"))),
                dict(key="lesson-3", coverage=dict(condition="调用备用函数并传入负三", observe="取反后得到正三")),
            ])
        if "从源码重新提炼一篇文章" in prompt:
            assert "数字先传给谁？" not in prompt and "递出数字时也交出处理办法" not in prompt
            assert "int serve(" in prompt and "return -x;" not in prompt
            return dict(topic="调用时能把函数一起交出去吗？", title="把数字和备用函数交给下一步",
                        question="传入负三时还会把谁的地址一起传过去？", goal="能指出调用时传入的两个参数")
        if "为初学者对齐一篇文章" in prompt:
            if "人工审核意见" in prompt:
                assert "用具体数字开头" in prompt and "负数怎样变成正数" in prompt
                assert "return -x;" in prompt and "int serve(" not in prompt
                self.server.feedback_writer += 1
                return dict(title="负三取反之后", question="负三取反后得到什么数？", goal="能判断负数取反后的符号")
            assert "负数为什么会变成正数？" in prompt
            assert "函数可以作为参数吗？" not in prompt
            if "return fallback(x);" in prompt:
                assert "return -x;" not in prompt
                self.server.aligned += 1
                return dict(title="哪种数字要交给备用函数", question="输入负三时为什么要调用备用函数？", goal="能判断负数是否交给备用函数")
            assert "return -x;" in prompt
            if self.server.aligned:
                assert "能判断负数是否交给备用函数" in prompt
                assert "同主题先修篇" in prompt and "输入负三时为什么要调用备用函数？" in prompt
                assert "负数和正数分别走哪条路？" not in prompt
                if self.server.stop_batch:
                    self.server.aligned += 1
                    return dict(missing="缺少依据")
            assert "int serve(" not in prompt
            self.server.aligned += 1
            goal = "能判断负数取反后的符号" if self.server.aligned == 1 else "能判断取反后是否得到零"
            return dict(title="负数取反后会得到什么", question="负三取反后得到什么数？", goal=goal)
        if "只修订点名的目录文案" in prompt:
            assert json.dumps('模板 {"goal":"修订后的文字"}', ensure_ascii=False)[1:-1] in prompt
            assert "函数可以作为参数吗？" not in prompt
            assert "return -x;" in prompt and "核验标记583" in prompt
            assert "输入负三时为什么要调用备用函数？" in prompt
            assert "return fallback(x);" not in prompt
            self.server.copy_repairs += 1
            return dict(goal="能判断负数取反后的符号")
        if "逐项核销本篇的历史问题" in prompt:
            assert "核验标记583" in prompt
            assert "当前文案" in prompt and "能判断负数取反后的符号" in prompt
            assert "quote" in prompt and "不要用 slot" in prompt
            self.server.copy_checks += 1
            return dict(decision="pass", reason="已核对当前目标", checks=[
                dict(id=1, evidence="负三取反后得到正三，目标能由返回值核对。")])
        if "独立审查一篇文章的标题" in prompt:
            assert "核验标记583" not in prompt
            if "负三取反仍是负数" in prompt:
                return dict(decision="revise", changes=[
                    dict(quote="负三取反仍是负数", reason="返回相反数，负三取反应为正三。")])
            if "负三取反之后" in prompt:
                assert "用具体数字开头" in prompt and "人工审核意见" in prompt
                self.server.feedback_review += 1
                return dict(decision="pass", reason="已用负三说明取反。")
            if "调用时能把函数一起交出去吗？" in prompt:
                assert "能指出调用时传入的两个参数" in prompt
                self.server.alignment_reviews += 1
                return dict(decision="pass", reason="两个参数都能从调用处核对。")
            if "能判断取反后是否得到零" in prompt:
                assert "输入负三时为什么要调用备用函数？" in prompt
                assert "return fallback(x);" not in prompt
                return dict(decision="revise", changes=[
                    dict(quote="能判断取反后是否得到零", reason="核验标记583，负三取反得到正三，目标应聚焦结果的符号。")])
            assert ("能判断负数取反后的符号" in prompt and "return -x;" in prompt
                    or "能判断负数是否交给备用函数" in prompt and "return fallback(x);" in prompt)
            text = self.server.messages[-1]["content"]
            if isinstance(text, list):
                text = "".join(chunk.get("text", "") for chunk in text)
            candidate = json.JSONDecoder().raw_decode(text.split("待审文案 ", 1)[1])[0]
            assert set(candidate) == {"title", "question", "goal"}
            assert "approved_experiment" in prompt
            self.server.alignment_reviews += 1
            return dict(decision="pass", reason="返回取反结果，能据此判断符号。")
        if "为初学者回答一个基础问题" in prompt:
            assert "函数可以作为参数吗？" in prompt
            assert "return -x;" in prompt and "return fallback(x);" in prompt
            assert "int serve(" not in prompt
            self.server.gap_requests += 1
            return dict(missing="第二篇只展示取反，没有提供传递函数的代码。")
        if "仅审核直接衔接" in prompt:
            assert "能指出调用时传入的两个参数" in prompt
            return dict(decision="pass", reason="增加了参数说明，后续仍可判断正负数的去向。")
        if "审阅一篇编程书大纲" in prompt:
            assert "reader_context" in prompt and "读者起点" in prompt
            assert "阅读主题" in prompt
            if not self.server.challenged:
                self.server.challenged = True
                return dict(decision="revise", changes=[
                    dict(slot="observe", reason="核对标记987，当前 main slot 没有需要修订的错误。")
                ])
            if "请重新独立裁决" in prompt:
                assert "核对标记987" not in prompt
                self.server.reassessed += 1
            return dict(decision="pass", reason="已核对数字的符号和转交位置。")
        if "审读中文编程书大纲" in prompt:
            return dict(status="pass", approved_articles=["lesson-1", "lesson-2", "lesson-3"], reason="已核对正负数的两条路径。")
        return dict(verdict="ok")


def fixture(tmp, server):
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
        subprocess.run(["git", *args], cwd=cwd, check=True)
    git("init", "-q")
    (cwd / "lib.c").write_text("""int recover(int x) { return -x; }
int route(int x, int (*fallback)(int)) {
 if (x < 0) return fallback(x);
 return x;
}
int serve(int x) { return route(x, &recover); }
""")
    git("add", "lib.c")
    git("-c", "user.name=Demo", "-c", "user.email=test@example.invalid", "commit", "-qm", "demo")
    server.challenged = False
    server.cards = server.edits = server.reassessed = 0
    return home, cwd, models


def run(tmp, server):
    home, cwd, models = fixture(tmp, server)
    result = call_chat(ROOT / "target/debug/latte-agent", cwd, models, dict(os.environ, LATTE_HOME=str(home)), "/code2book paths=lib.c")
    assert server.cards == server.edits == server.reassessed == 1, result[-1800:]
    assert "plan-workflow:code2book_plan:" in result, result[-1800:]
    assert "目录检查覆盖 3 篇" in result, result[-1800:]
    path, = (cwd / ".latte/code2book").glob("*/outline.json")
    book = json.loads(path.read_text())["outline"]
    assert book["title"] == "一个数字的旅程"
    chapters = book["parts"][0]["chapters"]
    assert [c["key"] for c in chapters] == ["topic-1", "topic-2"]
    assert chapters[1]["goal"] == "换成正三会怎样？ 预测两种输入的结果"
    assert chapters[0]["articles"][0]["title"] == "递出数字时也交出处理办法"
    assert chapters[1]["articles"][0]["reader"]["from"] == "lesson-1"
    outline = next((cwd / "docs/books").glob("*/OUTLINE.md")).read_text()
    assert "能预测负数的结果" in outline
    assert outline.count("#### 阅读主题　负数为什么会变成正数？") == 1
    assert outline.count("待补证　函数可以作为参数吗？") == 1
    assert [a["topic"]["question"] for a in chapters[1]["articles"]] == ["负数为什么会变成正数？"] * 2
    assert [a["source"]["symbol"] for a in chapters[1]["articles"]] == ["route", "recover"]

    server.gap_requests = 0
    before = path.read_bytes()
    result = call_chat(ROOT / "target/debug/latte-agent", cwd, models,
                       dict(os.environ, LATTE_HOME=str(home)), f"/book-read {path.parent.name} plan")
    plan = json.loads(next(line for line in result.splitlines() if line.startswith('{"book":')))
    assert plan["role"] == "mixed" and plan["calls"] == 2 and len(plan["rows"]) == 3
    for n, role in [(1, "book_technical"), (2, "book_editor")]:
        result = call_chat(ROOT / "target/debug/latte-agent", cwd, models,
                           dict(os.environ, LATTE_HOME=str(home)),
                           f"/book-read {path.parent.name} lesson-{n} deepseek-v4-flash auto")
        assert f'"role":"{role}"' in result and '"citation":' in result and path.read_bytes() == before
    result = call_chat(ROOT / "target/debug/latte-agent", cwd, models,
                       dict(os.environ, LATTE_HOME=str(home)),
                       f"/book-read {path.parent.name} lesson-3 missing-model auto")
    assert "未安排专项，未调用模型" in result and path.read_bytes() == before
    result = call_chat(ROOT / "target/debug/latte-agent", cwd, models,
                       dict(os.environ, LATTE_HOME=str(home)),
                       f"/book-read {path.parent.name} lesson-1 deepseek-v4-flash")
    assert '"label":"unsure"' in result and path.read_bytes() == before, result[-1800:]
    result = call_chat(ROOT / "target/debug/latte-agent", cwd, models,
                       dict(os.environ, LATTE_HOME=str(home)),
                       f"/book-read {path.parent.name} lesson-1 deepseek-v4-flash actor")
    assert '"focus":"actor"' in result and '"label":"unsure"' in result and path.read_bytes() == before
    result = call_chat(ROOT / "target/debug/latte-agent", cwd, models,
                       dict(os.environ, LATTE_HOME=str(home)),
                       f"/book-read {path.parent.name} lesson-1 deepseek-v4-flash spoiler")
    assert '"label":"unsure"' in result and "标签 revise 与结语矛盾" in result and "因此不构成障碍" in result

    result = call_chat(ROOT / "target/debug/latte-agent", cwd, models,
                       dict(os.environ, LATTE_HOME=str(home)),
                       f"/code2book --review {path.parent.name} lesson-2,lesson-3 --auto-gap")
    assert server.gap_requests == 1, result[-1800:]
    assert f"plan-workflow:code2book_plan:{path.parent.name}-" in result, result[-1800:]
    assert list((cwd / ".latte/code2book").glob("*/outline.json")) == [path]
    assert path.read_bytes() == before

    server.aligned = server.alignment_reviews = 0
    result = call_chat(ROOT / "target/debug/latte-agent", cwd, models,
                       dict(os.environ, LATTE_HOME=str(home)),
                       f"/code2book --review {path.parent.name} lesson-3 --align-topic")
    assert server.aligned == server.alignment_reviews == 1, result[-1800:]
    assert path.read_bytes() == before
    revised, = set((cwd / ".latte/code2book").glob("*/outline.json")) - {path}
    target = chapters[1]["articles"][1]
    target.update(title="负数取反后会得到什么", question="负三取反后得到什么数？")
    target["reader"]["goal"] = "能判断负数取反后的符号"
    assert json.loads(revised.read_text())["outline"] == book

    # Reversed input still follows reading order. A late missing answer must
    # never publish or review an incomplete proposal.
    server.copy_repairs = server.copy_checks = 0
    for server.stop_batch in (True, False):
        server.aligned = server.alignment_reviews = 0
        result = call_chat(ROOT / "target/debug/latte-agent", cwd, models,
                           dict(os.environ, LATTE_HOME=str(home)),
                           f"/code2book --review {path.parent.name} lesson-3,lesson-2 --align-topic")
        assert server.aligned == 2, result[-1800:]
        assert path.read_bytes() == before
        added = set((cwd / ".latte/code2book").glob("*/outline.json")) - {path, revised}
        if server.stop_batch:
            assert not added and not server.alignment_reviews, result[-1800:]
            assert f"plan-workflow:code2book_plan:{path.parent.name}-" in result
        else:
            assert "lesson-3 本篇退回 1/3" in result, result[-1800:]
            assert server.copy_repairs == server.copy_checks == 1, result[-1800:]
            assert server.alignment_reviews == 2, result[-1800:]
            combined, = added
            first = chapters[1]["articles"][0]
            first.update(title="哪种数字要交给备用函数", question="输入负三时为什么要调用备用函数？")
            first["reader"]["goal"] = "能判断负数是否交给备用函数"
            assert json.loads(combined.read_text())["outline"] == book


    previous = set((cwd / ".latte/code2book").glob("*/outline.json"))
    server.alignment_reviews = 0
    result = call_chat(ROOT / "target/debug/latte-agent", cwd, models,
                       dict(os.environ, LATTE_HOME=str(home)),
                       f"/code2book --review {path.parent.name} lesson-1 --refocus")
    assert server.alignment_reviews == 1, result[-1800:]
    assert path.read_bytes() == before
    refocused, = set((cwd / ".latte/code2book").glob("*/outline.json")) - previous
    expected = json.loads(before)["outline"]
    article = expected["parts"][0]["chapters"][0]["articles"][0]
    article.update(title="把数字和备用函数交给下一步", question="传入负三时还会把谁的地址一起传过去？")
    article["reader"]["goal"] = "能指出调用时传入的两个参数"
    article["topic"]["question"] = "调用时能把函数一起交出去吗？"
    assert json.loads(refocused.read_text())["outline"] == expected


    server.feedback_writer = server.feedback_review = 0
    previous = set((cwd / ".latte/code2book").glob("*/outline.json"))
    result = call_chat(ROOT / "target/debug/latte-agent", cwd, models,
                       dict(os.environ, LATTE_HOME=str(home)),
                       f"/code2book --review {path.parent.name} lesson-3 --align-topic --feedback 用具体数字开头")
    assert server.feedback_writer == server.feedback_review == 1, result[-1800:]
    edited, = set((cwd / ".latte/code2book").glob("*/outline.json")) - previous
    expected = json.loads(revised.read_text())["outline"]
    expected["parts"][0]["chapters"][1]["articles"][1]["title"] = "负三取反之后"
    assert json.loads(edited.read_text())["outline"] == expected
    assert path.read_bytes() == before


    # Reject a manual draft without reserving or executing a writer pass.
    seen = set((cwd / ".latte/workflow-runs").glob("wf-book_outline-*.jsonl"))
    previous = set((cwd / ".latte/code2book").glob("*/outline.json"))
    edit = dict(title="负三取反仍是负数", question="负三取反后得到什么数？", goal="能判断负数取反后的符号")
    def submit_edit(fail):
        return call_chat(ROOT / "target/debug/latte-agent", cwd, models,
                         dict(os.environ, LATTE_HOME=str(home)),
                         f"/code2book --review {path.parent.name} lesson-3 --apply-copy "
                         + json.dumps(edit, ensure_ascii=False), expect_failure=fail)
    result = submit_edit(True)
    assert "人工稿未通过" in result and "delegate tech_writer" not in result, result[-1800:]
    failed, = set((cwd / ".latte/workflow-runs").glob("wf-book_outline-*.jsonl")) - seen
    records = [json.loads(line) for line in failed.read_text().splitlines()]
    assert records[-1]["type"] == "failure"
    assert any(r.get("output_key") == "outline_review" and "REJECT" in r["output"] for r in records)
    assert previous == set((cwd / ".latte/code2book").glob("*/outline.json"))
    edit["title"] = "负三取反后会得到什么"
    result = submit_edit(False)
    assert "delegate tech_writer" not in result, result[-1800:]
    accepted, = set((cwd / ".latte/code2book").glob("*/outline.json")) - previous
    expected["parts"][0]["chapters"][1]["articles"][1]["title"] = edit["title"]
    assert json.loads(accepted.read_text())["outline"] == expected
    assert path.read_bytes() == before


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Editor) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            run(Path(tmp), server)
        finally:
            server.shutdown()
    print("PASS: verified lesson cards, independent editing and board proposal")
