"""Generate a book in UI, restart, verify bridge recall, then sync from CLI."""
import json
import os
import socket
import sqlite3
import subprocess
import tempfile
import threading
import time
import urllib.request
from http.server import ThreadingHTTPServer
from pathlib import Path

from code2book_editor_chat import Editor, ROOT, call_chat, fixture


def run(tmp, server):
    home, cwd, models = fixture(tmp, server)
    binary = ROOT / "target/debug/latte-agent"
    cfg = cwd / ".latte/memory.toml"
    cfg.parent.mkdir(exist_ok=True)
    db = tmp / "db.sqlite"
    cfg.write_text(f'[backend]\ntype="sqlite"\npath="{db}"\n')
    env = dict(os.environ, LATTE_HOME=str(home),
               LATTE_BOOK_MEMORY_AUTO="1", NO_PROXY="localhost,127.0.0.1")
    env.pop("LATTE_AGENT_MEMORY_CONFIG", None)
    (tmp / "static").mkdir()
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def api(path, body=None):
        request = urllib.request.Request(
            f"http://127.0.0.1:{port}/api/{path}",
            data=None if body is None else json.dumps(body).encode(),
            headers={"Content-Type": "application/json"})
        return json.loads(opener.open(request, timeout=10).read() or b"null")

    def wait(check):
        for _ in range(250):
            assert proc.poll() is None
            try:
                value = check()
                if value:
                    return value
            except OSError:
                pass
            time.sleep(.12)
        raise AssertionError("UI timeout")

    for restart in (False, True):
        proc = subprocess.Popen(
            [binary, "ui", "--port", str(port), "--static-dir", tmp / "static",
             "--models-config", models, "--agents-config", tmp / "agents.toml",
             "--model-id", "deepseek-v4-flash"],
            env=env, cwd=cwd, stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT)
        try:
            wait(lambda: api("sessions") is not None)
            if not restart:
                sid = api("sessions", {})["session_id"]
                api("chat/command", dict(session_id=sid, command="/code2book paths=lib.c"))
                state = wait(lambda: next((cwd / ".latte/code2book").glob("*/memory.json"), None))
                assert len(json.loads(state.read_text())["records"]) == 3
                book = state.parent.name
                plan=json.loads((state.parent/"outline.json").read_text())["teaching_plan"]
                assert len(plan)==3 and plan["lesson-2"]["points"][0]["id"]=="lesson-2#claim"
                assert all(row["question"] and row["points"][0]["test"] for row in plan.values())
                assert all("excerpt" not in p for row in plan.values() for p in row["points"])
                wait(lambda: any(p["type"] == "PlanProposed" for p in
                                 api(f"chat/pending-prompts?id={sid}")))
            else:
                report = api(f"books/{book}/semantic-trial",
                             dict(key="lesson-2", model="deepseek-v4-flash", focus="bridge"))
                assert report["memory"]["provider"] == "sqlite" and report["memory"]["hits"] > 0
                assert report["verdict"]["label"] == "clear"
        finally:
            proc.terminate()
            proc.wait(timeout=10)

    def sync():
        result = call_chat(binary, cwd, models, env, f"/book-read {book} sync")
        return next(json.loads(l) for l in result.splitlines() if l.startswith("{"))

    assert sync()["changed"] == 0
    before = state.read_bytes()
    lock = state.with_suffix(".lock")
    lock.unlink()
    (home / "memory.toml").write_text(cfg.read_text())
    cfg.write_text("# opt out for this project\n")
    assert sync()["receipt"] == "disabled"
    assert not lock.exists() and state.read_bytes() == before
    preview = call_chat(binary, cwd, models, env, f"/book-read {book} recall lesson-2")
    assert '"status":"local"' in preview
    cfg.unlink()
    assert sync()["changed"] == 0
    cfg.write_text(f'[backend]\ntype="sqlite"\npath="{tmp}/missing/file"\n')
    call_chat(binary, cwd, models, env, f"/book-read {book} sync", expect_failure=True)
    assert state.read_bytes() == before
    preview = call_chat(binary, cwd, models, env, f"/book-read {book} recall lesson-2")
    assert '"status":"fallback"' in preview
    cfg.write_text(f'[backend]\ntype="sqlite"\npath="{tmp}/other.sqlite"\n')
    assert sync()["changed"] == 3
    with sqlite3.connect(db) as store:
        assert store.execute("SELECT COUNT(*) FROM memories").fetchone()[0] == 3
    print("PASS UI outline, restart, semantic recall, Chat sync, failure and backend switch")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as work, ThreadingHTTPServer(("127.0.0.1", 0), Editor) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            run(Path(work), server)
        finally:
            server.shutdown()
