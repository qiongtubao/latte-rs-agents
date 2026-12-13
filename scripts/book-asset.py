#!/usr/bin/env python3
"""Import one operator-selected file or HTTPS image for offline book export."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import tempfile
from urllib.parse import urlsplit
from urllib.request import urlopen


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("article", help="book/chapter/article")
    parser.add_argument("source", help="local file or HTTPS URL")
    parser.add_argument("--repo", type=Path, default=Path.cwd())
    parser.add_argument("--label", required=True, help="caption using letters, numbers, spaces, _ or -")
    parser.add_argument("--sha256", help="expected SHA-256, required for HTTPS")
    args = parser.parse_args()
    if not re.fullmatch(r"[a-z0-9_-]{1,100}(/[a-z0-9_-]{1,100}){2}", args.article):
        parser.error("invalid article")
    if not re.fullmatch(r"[\w -]{1,60}", args.label) or not args.label.strip():
        parser.error("invalid caption")
    book, chapter, article = args.article.split("/")
    root = args.repo.resolve() / ".latte/code2book" / book
    data = json.loads((root / "outline.json").read_text())
    if not any(c["key"] == chapter and a["key"] == article for p in data["outline"]["parts"]
               for c in p["chapters"] for a in c["articles"]):
        parser.error("unknown article")
    url = urlsplit(args.source)
    ext = Path(url.path).suffix.lower()
    if ext not in (".png", ".jpg", ".jpeg", ".gif", ".webp", ".txt", ".pdf"):
        parser.error("unsupported file type")
    if url.scheme and (url.scheme != "https" or not args.sha256):
        parser.error("remote assets require HTTPS and --sha256")
    with (urlopen(args.source, timeout=30) if url.scheme else open(args.source, "rb")) as source:
        if url.scheme and urlsplit(source.geturl()).scheme != "https":
            parser.error("expected HTTPS")
        raw = source.read(8 * 1024 * 1024 + 1)
    if not 0 < len(raw) <= 8 * 1024 * 1024:
        parser.error("empty file or over 8 MiB")
    digest = hashlib.sha256(raw).hexdigest()
    if args.sha256 and args.sha256.lower() != digest:
        parser.error("SHA-256 mismatch")
    directory = root / "assets" / chapter / article
    if directory.resolve() != directory:
        parser.error("asset directory may not contain symbolic links")
    directory.mkdir(parents=True, exist_ok=True)
    target = directory / (args.label.strip() + ".json")
    with tempfile.NamedTemporaryFile(dir=directory, delete=False) as f:
        f.write(raw)
    os.replace(f.name, directory / (digest + ext))
    with tempfile.NamedTemporaryFile(mode="w", dir=directory, delete=False) as f:
        json.dump({"file": digest + ext, "revision": data["revision"]}, f)
    os.replace(f.name, target)
    print(target)


if __name__ == "__main__":
    main()
