"""Offline cross-session smoke test. No model or real home configuration."""
import argparse
import json
import os
import socket
import subprocess
import tempfile
import threading
import time
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from code2book_chat_e2e import ROOT, call_chat, config


def check_mcp(binary, path, repo, chat):
    def invoke(name, **args):
        messages = [
            ("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                            "clientInfo": {"name": "latte-test", "version": "1"}}),
            ("tools/call", {"name": name, "arguments": args}),
        ]
        data = [json.dumps(dict(jsonrpc="2.0", id=i, method=k, params=v))
                for i, (k, v) in enumerate(messages)]
        data.insert(1, '{"jsonrpc":"2.0","method":"notifications/initialized"}')
        out = subprocess.check_output([binary, path, repo, "agent", "--write"],
                                      input="\n".join(data) + "\n", text=True, timeout=10)
        result = json.loads(out.splitlines()[-1])["result"]
        assert not result["isError"], result
        return json.loads(result["content"][0]["text"])

    assert invoke("memory_recall", query="缓存")["hits"][0]["id"] == "rule"
    assert invoke("memory_retain", id="mcp", text="外部约定")["receipt"] == "stored"
    assert chat("recall 约定")["hits"][0]["text"] == "外部约定"
    print("PASS MCP bidirectional sharing")


class Reader(BaseHTTPRequestHandler):
    """Ask the UI runner for a tool call, then inspect the next model input."""

    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        names = {t["function"]["name"] for t in req.get("tools", [])}
        found = any(m["role"] == "tool" and "先解释 缓存命中" in str(m["content"])
                    for m in req["messages"])
        delta = {"role": "assistant", "content": "ok"}
        if "memory_recall" in names and "memory_retain" not in names:
            if found:
                self.server.received.set()
            else:
                delta = {"role": "assistant", "tool_calls": [
                    dict(index=0, id="call_123", type="function",
                         function=dict(name="memory_recall", arguments='{"query":"缓存"}'))]}

        def chunk(value, finish=None):
            return "data: " + json.dumps(dict(
                id="chatcmpl-demo", object="chat.completion.chunk", created=1,
                model="deepseek-v4-flash", choices=[dict(index=0, finish_reason=finish, delta=value)]
            )) + "\n\n"

        data = chunk(delta) + chunk({}, "tool_calls" if "tool_calls" in delta else "stop")
        body = (data + "data: [DONE]\n\n").encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def check_ui(binary, repo, models, env, mcp=None):
    tmp = models.parent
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
        return json.loads(opener.open(request, timeout=4).read() or b"null")

    with ThreadingHTTPServer(("127.0.0.1", 0), Reader) as server:
        server.received = threading.Event()
        threading.Thread(target=server.serve_forever, daemon=True).start()
        models.write_text(config(server.server_port))
        proc = subprocess.Popen(
            [binary, "ui", "--port", str(port), "--static-dir", tmp / "static",
             "--models-config", models, "--agents-config", tmp / "agents.toml",
             "--model-id", "deepseek-v4-flash"],
            env=dict(env, NO_PROXY="127.0.0.1,localhost"), cwd=repo,
            stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT)
        try:
            for _ in range(120):
                assert proc.poll() is None, "UI server exited"
                try:
                    if "memory_recall" in {t["id"] for t in api("tools")["tools"]}:
                        break
                except OSError:
                    pass
                time.sleep(.15)
            else:
                raise AssertionError("memory_recall missing from tool panel")
            if mcp:
                servers = api("tools")["mcp_servers"]
                assert servers == [f"{mcp} {repo}/.latte/memory.toml {repo} agent"], servers
                def tool(name, **args):
                    result = api("tools/test", dict(tool_id=name, args=args))
                    assert result["ok"], result
                    return json.loads(result["response"])
                assert tool("mcp_list")["count"] == 1
                call = tool("mcp_call", server_index=0, tool="memory_recall",
                            arguments={"query": "缓存"})
                assert json.loads(call["content"][0]["text"])["hits"][0]["id"] == "rule"
            sid = api("sessions", {})["session_id"]
            api("chat/send", dict(session_id=sid, message="请查询有关缓存的项目记忆"))
            assert server.received.wait(20), "missing read-only tool result"
            if mcp:
                assert tool("mcp_list")["count"] == 1
                print("PASS persistent MCP registration and single connection")
            print("PASS UI recall from CLI session")
        finally:
            proc.terminate()
            proc.wait(timeout=10)
            server.shutdown()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--mcp", type=Path, help="path to latte-memory executable")
    parser.add_argument("--ui", action="store_true")
    args = parser.parse_args()
    binary = ROOT / "target/debug/latte-agent"
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work)
        home, repo, other = tmp / "home", tmp / "repo", tmp / "other"
        for folder in (home, repo, other):
            folder.mkdir()
        subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
        nested = repo / "src"
        nested.mkdir()
        models = tmp / "models.toml"
        models.write_text(config(1))
        (tmp / "agents.toml").write_text('''[roles.manager]
id = "manager"
name = "manager"
category = "planning"
model_tier = "standard"
model_chain = ["deepseek-v4-flash"]
tools = ["read"]
''')
        env = dict(os.environ, HOME=str(home), LATTE_HOME=str(home / ".latte"))
        env.pop("LATTE_AGENT_MEMORY_CONFIG", None)
        env.pop("LATTE_AGENT_MEMORY_WRITE", None)

        def chat(cmd, cwd=repo):
            out = call_chat(binary, cwd, models, env, "/memory " + cmd)
            return next(json.loads(l) for l in out.splitlines() if l.startswith("{"))

        assert not chat("status")["recall"]
        path = home / ".latte/memory.toml"
        path.parent.mkdir(exist_ok=True)
        path.write_text(f'[backend]\ntype="sqlite"\npath="{tmp / "memory.db"}"\n')
        assert chat("status") == dict(namespace="agent", recall=True, retain=False)
        call_chat(binary, repo, models, env, "/memory retain x forbidden", expect_failure=True)
        env["LATTE_AGENT_MEMORY_WRITE"] = "1"
        assert chat("retain rule 先解释 缓存命中", nested)["receipt"] == "stored"
        del env["LATTE_AGENT_MEMORY_WRITE"]
        assert chat("recall 缓存")["hits"][0]["text"] == "先解释 缓存命中"
        assert chat("recall 缓存", other)["hits"] == []
        assert chat("recall forbidden")["hits"] == []
        local = repo / ".latte/memory.toml"
        local.parent.mkdir(exist_ok=True)
        for disabled in ("", "  # disabled \n", "[backend]\n", '[backend]\ntype="off"'):
            local.write_text(disabled)
            assert not chat("status")["recall"]
        local.write_text("invalid TOML")
        assert chat("recall 缓存")["hits"][0]["id"] == "rule"
        local.write_text(f'[backend]\ntype="sqlite"\npath="{tmp / "local.db"}"\n')
        assert chat("recall 缓存")["hits"] == []
        assert chat("recall 缓存", nested)["hits"][0]["id"] == "rule"
        env["LATTE_AGENT_MEMORY_CONFIG"] = str(path)
        assert chat("recall 缓存")["hits"][0]["id"] == "rule"
        del env["LATTE_AGENT_MEMORY_CONFIG"]
        local.unlink()
        del env["LATTE_HOME"]
        assert chat("recall 缓存")["hits"][0]["id"] == "rule"
        print("PASS project memory: cwd/global/override, empty/off, readonly, persist, project isolation")
        if args.mcp:
            check_mcp(args.mcp, path, repo, chat)
        if args.ui:
            if args.mcp:
                mcp = args.mcp.resolve()
                spec = path.parent / "mcp.d" / "latte-memory.toml"
                spec.parent.mkdir()
                spec.write_text(f'project = "{repo}"\ncommand = "{mcp}"\n')
                local.write_text(path.read_text())
                assert chat("recall 缓存")["hits"][0]["id"] == "rule"
                check_ui(binary, repo, models, env, mcp)
            else:
                check_ui(binary, repo, models, env)


if __name__ == "__main__":
    main()
