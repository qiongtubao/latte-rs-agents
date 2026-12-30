"""Run after cargo build -p latte-agent-cli. No remote model or user book required."""
import json
import os
import shutil
import subprocess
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


class Writer(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, prompt):
        page = self.server.page
        if "完稿追问复核" in prompt:
            assert page == "one" and all(q in prompt for q in (QUESTION, LOCAL, PARKED))
            self.server.triage += 1
            if self.server.triage == 1:
                return dict(decisions=[dict(answer=ANSWER)])  # omit two questions
            assert "逐项回答全部" in prompt
            return dict(explanation=REVISION + ANSWER,
                        decisions=[dict(answer=REVISION), dict(target=None), dict(target="three")])
        if page == "two":
            assert QUESTION not in prompt
        if "独立盲读" in prompt:
            assert "再次调用会发生变化吗？" in prompt
            for private in ["仍然得到相同的整数六十四", "int alloc(void)", "callback_ctx", PARKED, "followups"]:
                assert private not in prompt, private
            self.server.readers.append(page)
            if page == "two":
                return dict(prediction="再次调用也返回六十四", reason="从固定数值推出", questions=[])
            return dict(prediction="再次调用也返回六十四", reason="函数体直接返回固定数值",
                        questions=[dict(quote="直接返回整数六十四", question="结果依赖外部状态吗？"),
                                   dict(quote="原文没有的句子", question="虚构的疑问会传递吗？")])
        if "用只写过简单程序的读者视角审读" in prompt or "审阅开场" in prompt:
            assert "盲读记录" in prompt and "再次调用也返回六十四" in prompt
            assert ("结果依赖外部状态吗？" in prompt) == (page != "two")
            assert "虚构的疑问" not in prompt
            if page == "three":
                assert QUESTION in prompt and "单独核对跨篇追问" in prompt
            return dict(summary="函数返回值是多少？", findings=[], advisories=[])
        if "逐行解释固定版本" in prompt:
            result = dict(notes=[dict(line=1, text="直接返回整数常量六十四")])
            if page == "one":
                result["reader_questions"] = [LOCAL]
            return result
        if "本批只写一个可复现" in prompt:
            result = dict(example_input="调用不需要参数的函数 alloc()",
                        example_reason="函数体直接返回固定的整数六十四。",
                        example_result="调用者得到整数六十四。")
            if page == "one":
                result["reader_questions"] = [LOCAL, PARKED]  # repeated question
            return result
        if "只写入门文章的开场" in prompt or "只写开场" in prompt:
            return dict(introduction="调用 alloc() 时会得到多少？", recap=ANSWER)
        assert "本批只写本篇术语" in prompt or "本批只写术语" in prompt
        body = dict(terms={"返回值": "交给调用方的计算结果"}, explanation=ANSWER,
                    self_check="再次调用会发生变化吗？", answer="仍然得到相同的整数六十四。")
        if page == "one":
            assert LOCAL in prompt and PARKED in prompt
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
        result = self.reply(json.dumps(request["messages"], ensure_ascii=False))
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
    chapter = dict(key="ch", title="入口", goal="验证返回值", articles=articles)
    part = dict(title="函数", goal="理解调用", chapters=[chapter])
    book = dict(schema_version=1, revision=git("rev-parse", "HEAD"), format="both",
                review_sources={}, outline=dict(title="返回值", promise="阅读返回值", parts=[part]))
    (dest / "outline.json").write_text(json.dumps(book, ensure_ascii=False))
    env = dict(os.environ, LATTE_HOME=str(home))
    server.attempts = server.triage = 0
    server.readers = []
    for page in keys:
        server.page = page
        result = call_chat(ROOT / "target/debug/latte-agent", cwd, models, env, f"/book-write book/ch/{page}")
        assert (dest / f"published/ch/{page}.json").exists(), result[-900:]
    assert server.attempts == server.triage == 2
    assert server.readers == keys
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


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Writer) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            run(Path(tmp), server)
        finally:
            server.shutdown()
    print("PASS: question triage, blind reader isolation, quote checks, callback and both formats")
