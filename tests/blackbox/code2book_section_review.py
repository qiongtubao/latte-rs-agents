"""CLI pause -> UI edits -> CLI checkpoint -> mandatory re-review. Offline model."""
import hashlib
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import threading
import time
import urllib.request
from urllib.error import HTTPError
from http.server import ThreadingHTTPServer

import code2book_callback_chat as fixture


class Writer(fixture.Writer):
    def reply(self, prompt):
        if not self.server.uncertain and "合稿覆盖审核" in prompt:
            self.server.observed.append(prompt)
        if "资深顾问（Advisor）" in prompt:
            return dict(advice="无需额外修改。")
        return super().reply(prompt)


def check(tmp, server):
    server.memory="absent"
    server.sections=server.uncertain=True
    server.reader_plan=False
    server.observed=[]
    fixture.run(tmp,server)
    cwd=tmp/"checkout"
    root=cwd/".latte/code2book/book"
    binary=fixture.ROOT/"target/debug/latte-agent"
    with socket.socket() as sock:
        sock.bind(("127.0.0.1",0))
        port=sock.getsockname()[1]
    client=urllib.request.build_opener(urllib.request.ProxyHandler({}))
    env=dict(os.environ,LATTE_HOME=str(tmp/"home"),LATTE_BOOK_MEMORY_AUTO="1")
    env.pop("LATTE_AGENT_MEMORY_CONFIG",None)
    def editor(body, reject=False):
        req=urllib.request.Request(f"http://127.0.0.1:{port}/api/books/book/manuscript/ch/one/review",
            data=json.dumps(body).encode(),headers={"content-type":"application/json"})
        try:
            result=json.load(client.open(req,timeout=10))
        except HTTPError as e:
            reason=e.read().decode()
            if reject and e.code==400:
                return reason
            raise AssertionError(reason)
        assert not reject
        return result

    (tmp/"static").mkdir()
    ui=subprocess.Popen([binary,"ui","--port",str(port),"--static-dir",tmp/"static",
        "--models-config",tmp/"models.toml","--agents-config",tmp/"agents.toml","--model-id","deepseek-v4-flash"],
        cwd=cwd,env=env,stdout=subprocess.DEVNULL,stderr=subprocess.STDOUT)
    try:
        for _ in range(100):
            try:
                client.open(f"http://127.0.0.1:{port}/api/books/memory-policy",timeout=3).close()
                break
            except OSError:
                time.sleep(.15)
        paused=json.loads((root/"section-review/ch/one.json").read_text())
        paused["snapshot"]=hashlib.sha256(json.dumps(paused,ensure_ascii=False,separators=(",",":")).encode()).hexdigest()
        assert "需要人工复核" in paused["item"]["reason"]
        assert len(paused["item"]["checks"]) == 2
        before=paused["item"]["passages"]
        change=dict(action="save_section_edit",snapshot=paused["snapshot"],
                    condition=before.get("condition"),explanation=before["explanation"])
        assert "未改变" in editor(change,True)
        change["explanation"]+=fixture.FIXED_CLAIM
        assert "只能编辑" in editor(dict(change, condition="新加前提"), True)
        first=editor(change)
        assert "已变化" in editor(change,True)
        assert "binding" not in first
        change["snapshot"]=first["snapshot"]
        change["explanation"]+="返回语句给出固定值。"
        updated=editor(change)
        assert updated["history"][-1]["edit"]==first["edit"]
        assert not (root/"published/ch/one.json").exists()
    finally:
        ui.terminate()
        ui.wait(timeout=10)
    server.uncertain=False
    saved=list(server.section_calls)
    result=fixture.call_chat(binary,cwd,tmp/"models.toml",env,"/wf-resume "+paused["workflow"])
    assert server.observed and change["explanation"] in server.observed[0],result[-1200:]
    assert server.audits == [1, 2, 2, "merged", "merged"], server.audits
    assert server.section_calls==saved,server.section_calls
    draft=json.loads((root/"published/ch/one.json").read_text())
    assert draft["explanation"]==change["explanation"]


if __name__=="__main__":
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1",0),Writer) as server:
        threading.Thread(target=server.serve_forever,daemon=True).start()
        try:
            check(Path(tmp),server)
        finally:
            server.shutdown()
    print("PASS human revision, stale edits, checkpoint and coverage review")
