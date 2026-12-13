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
    parser.add_argument("--auto", type=Path, help="trusted external per-article configuration")
    parser.add_argument("--probe", type=Path, help="trusted executable, reads one line from stdin")
    parser.add_argument("--input")
    parser.add_argument("--expect", help="expected single line of stdout")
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
    if args.auto:
        if not args.auto.is_absolute() or args.auto.resolve().is_relative_to(args.repo.resolve()):
            parser.error("--auto must be a trusted absolute file outside the repository")
        config = json.loads(args.auto.read_text())
        if not isinstance(config, dict):
            parser.error("expected a JSON object keyed by book/chapter/article")
        if args.article not in config:
            return
        entry = config[args.article]
        if (not isinstance(entry, dict) or entry.get("revision") != revision
                or not Path(entry.get("repo", "")).is_absolute()
                or Path(entry["repo"]).resolve() != args.repo.resolve()):
            parser.error("configured repository or revision mismatch")
        args.probe = Path(entry["probe"])
        if not args.probe.is_absolute() or directory.resolve().is_relative_to(args.repo.resolve()):
            parser.error("automatic probes need an absolute program and an external receipt store")
        args.input, args.expect = entry["input"], entry["expect"]
        args.timeout = entry.get("timeout", 120)
    if not args.probe or type(args.timeout) is not int or args.timeout <= 0:
        parser.error("specify a probe and a positive timeout")
    for value in (args.input, args.expect):
        if not isinstance(value, str) or not value.strip() or len(value.encode()) > 1024 or any(c in value for c in "\r\n<>`"):
            parser.error("input and expected output must be plain single lines up to 1024 bytes")
    probe = args.probe.resolve(strict=True)
    digest = hashlib.sha256(probe.read_bytes()).hexdigest()
    target = directory / (args.article + ".json")
    receipt = dict(article=args.article, revision=revision, probe_sha256=digest,
                   input=args.input, result=args.expect)
    if args.auto:
        if entry.get("probe_sha256") != digest:
            parser.error("configured probe digest mismatch")
        if target.is_file() and json.loads(target.read_text()) == receipt:
            print(target)
            return
    target.parent.mkdir(parents=True, exist_ok=True)
    target.unlink(missing_ok=True)
    with tempfile.TemporaryDirectory(prefix="book-experiment-") as tmp:
        cwd = Path(tmp) / "source"
        git = ["git", "-c", "core.hooksPath=/dev/null"]
        subprocess.run(git + ["clone", "-q", "--no-checkout", "--no-hardlinks",
                              str(args.repo.resolve()), str(cwd)], check=True, timeout=args.timeout)
        subprocess.run(git + ["checkout", "-q", "--detach", revision], cwd=cwd, check=True, timeout=args.timeout)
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
    with tempfile.NamedTemporaryFile(mode="w", dir=target.parent, delete=False) as saved:
        json.dump(receipt, saved, ensure_ascii=False)
    os.replace(saved.name, target)
    print(target)


if __name__ == "__main__":
    main()
