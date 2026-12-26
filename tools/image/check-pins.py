#!/usr/bin/env python3
"""Check the exact Docker Hub index and GitHub Actions used by CI and releases."""

import hashlib
import json
from pathlib import Path
import re

root = Path(__file__).resolve().parents[2]
pins = json.loads((root / "images/base-pins.json").read_bytes())
index = (root / "images/rust-index.json").read_bytes()
digest = hashlib.sha256(index).hexdigest()
builder = pins["builder"]
if not re.fullmatch(r"docker.io/library/rust:1\.\d+\.\d+-alpine@sha256:" + digest, builder):
    raise SystemExit("Builder must pin the official Rust Alpine index by digest")

platforms = {
    item["platform"]["architecture"]: item["digest"]
    for item in json.loads(index)["manifests"]
    if item["platform"]["os"] == "linux"
    and item["platform"]["architecture"] in ("amd64", "arm64")
}
if platforms.keys() != {"amd64", "arm64"} or platforms != pins["platforms"]:
    raise SystemExit("Expected both pinned Linux platforms in rust-index.json")

recipe = (root / "Containerfile").read_text()
if re.findall(r"^\s*FROM\s+(.+)$", recipe, re.I | re.M) != [builder + " AS build", "scratch"]:
    raise SystemExit("Unexpected Containerfile base images")

for path in (root / ".github/workflows").glob("*.y*ml"):
    for line in path.read_text().splitlines():
        if not re.match(r"\s*(?:-\s*)?uses:", line):
            continue
        ref = line.split("uses:", 1)[1].split("#", 1)[0].strip()
        if ref == "./.github/workflows/ci.yml":
            continue
        action, _, commit = ref.partition("@")
        if not re.fullmatch("[a-f0-9]{40}", commit) or pins["actions"].get(action) != commit:
            raise SystemExit(f"{path.name}: unexpected action {ref}")

print("Verified Rust index, Linux amd64/arm64 manifests, Containerfile and workflow pins")
