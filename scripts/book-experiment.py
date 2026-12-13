#!/usr/bin/env python3
"""Run an operator-selected probe against a book's pinned Git commit."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("article", help="book/chapter/article")
    parser.add_argument("--repo", type=Path, default=Path.cwd())
    parser.add_argument("--probe", required=True, type=Path, help="trusted executable, reads one line from stdin")
    parser.add_argument("--input", required=True)
    parser.add_argument("--expect", required=True, help="expected single line of stdout")
    parser.add_argument("--timeout", type=int, default=120)
    args = parser.parse_args()
    directory = Path(os.environ.get("LATTE_BOOK_EXPERIMENT_DIR", ""))
    if not directory.is_absolute():
        parser.error("set LATTE_BOOK_EXPERIMENT_DIR to a trusted absolute directory")
    if not re.fullmatch(r"[a-z0-9_-]{1,100}(/[a-z0-9_-]{1,100}){2}", args.article):
        parser.error("invalid book/chapter/article key")
    book, chapter, article = args.article.split("/")
    data = json.loads((args.repo / ".latte/code2book" / book / "outline.json").read_text())
    if not any(c["key"] == chapter and a["key"] == article for p in data["outline"]["parts"]
               for c in p["chapters"] for a in c["articles"]):
        parser.error("article not found in outline")
    revision = data["revision"]
    if not re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}", revision):
        parser.error("invalid revision")
    for value in (args.input, args.expect):
        if not value.strip() or len(value.encode()) > 1024 or any(c in value for c in "\r\n<>`"):
            parser.error("input and expected output must be plain single lines up to 1024 bytes")
    probe = args.probe.resolve(strict=True)
    digest = hashlib.sha256(probe.read_bytes()).hexdigest()
    target = directory / (args.article + ".json")
    target.parent.mkdir(parents=True, exist_ok=True)
    target.unlink(missing_ok=True)
    with tempfile.TemporaryDirectory(prefix="book-experiment-") as tmp:
        cwd = Path(tmp) / "source"
        git = ["git", "-c", "core.hooksPath=/dev/null"]
        subprocess.run(git + ["clone", "-q", "--no-checkout", "--no-hardlinks",
                              str(args.repo.resolve()), str(cwd)], check=True)
        subprocess.run(git + ["checkout", "-q", "--detach", revision], cwd=cwd, check=True)
        with tempfile.TemporaryFile() as output:
            proc = subprocess.Popen([str(probe)], cwd=cwd, stdin=subprocess.PIPE, stdout=output,
                                    start_new_session=True)
            try:
                proc.communicate((args.input + "\n").encode(), timeout=args.timeout)
            except subprocess.TimeoutExpired:
                os.killpg(proc.pid, signal.SIGKILL)
                proc.wait()
                parser.error("experiment timed out")
            output.seek(0)
            result = output.read(1026)
            if proc.returncode or result not in (args.expect.encode(), (args.expect + "\n").encode()):
                parser.error("probe failed or stdout did not match --expect")
    receipt = dict(article=args.article, revision=revision, probe_sha256=digest,
                   input=args.input, result=args.expect)
    with tempfile.NamedTemporaryFile(mode="w", dir=target.parent, delete=False) as saved:
        json.dump(receipt, saved, ensure_ascii=False)
    os.replace(saved.name, target)
    print(target)


if __name__ == "__main__":
    main()
