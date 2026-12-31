"""Opt-in live model evaluation. Only a temporary synthetic book is reviewed."""
import argparse
import json
from http.server import ThreadingHTTPServer
from pathlib import Path
import socket
import subprocess
import tempfile
import threading
import time
import urllib.request

from code2book_publication import Editor, fixture


def evaluate(tmp, model):
    with ThreadingHTTPServer(("127.0.0.1", 0), Editor) as server:
        server.memory = "enabled"
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            fixture.run(tmp, server)
        finally:
            server.shutdown()

    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    binary = fixture.ROOT / "target/debug/latte-agent"
    static = tmp / "static"
    static.mkdir()
    client = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def api(path, body=None):
        req = urllib.request.Request(
            f"http://127.0.0.1:{port}/api/books/{path}",
            data=None if body is None else json.dumps(body).encode(),
            headers={"Content-Type": "application/json"},
        )
        with client.open(req, timeout=65) as response:
            return json.load(response)

    url = "book/manuscript/ch/one"

    def review(before, after):
        rev = api(url)["revision"]
        assert before in rev["markdown"]
        rev["markdown"] = rev["markdown"].replace(before, after, 1)
        rev = api(url, rev)["revision"]
        report = api(url + "/review", dict(action="review", model=model,
                     base=rev["base"], version=rev["version"]))
        print(after, report["verdict"]["label"], report["impact"],
              report["comparison"].get("retry_reason"),
              report["comparison"].get("diagnostic"), flush=True)
        return report

    process = subprocess.Popen(
        [binary, "ui", "--port", str(port), "--static-dir", static],
        cwd=tmp / "checkout", stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    try:
        for _ in range(80):
            assert process.poll() is None
            try:
                models = api("reader-models")
                break
            except OSError:
                time.sleep(.25)
        else:
            raise TimeoutError("UI did not start")
        assert model in models, models
        polish = "调用 alloc() 时会拿到多少？"
        good = review("调用 alloc() 时会得到多少？", polish)
        bad = review(polish, "调用 alloc() 会得到整数六十五。")
        assert good["token"] and not good["impact"], good["comparison"]
        assert set(good["comparison"]["exempt"]) == {"two", "three"}
        assert not bad["token"] and bad["verdict"]["label"] == "revise", bad["verdict"]
        assert set(bad["impact"]) == {"two", "three"}, bad["comparison"]
    finally:
        process.terminate()
        process.wait(timeout=10)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--model", required=True)
    with tempfile.TemporaryDirectory() as name:
        evaluate(Path(name), parser.parse_args().model)
