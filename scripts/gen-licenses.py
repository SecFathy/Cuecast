#!/usr/bin/env python3
"""Writes THIRD_PARTY_LICENSES.txt: the license text of every Rust crate that is
compiled into the macOS app (as required by MIT / Apache-2.0 / BSD licenses)."""
import glob, json, os, subprocess, sys

root = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..")
tauri = os.path.join(root, "src-tauri")
meta = json.loads(subprocess.check_output(
    ["cargo", "metadata", "--format-version", "1", "--filter-platform", "aarch64-apple-darwin"], cwd=tauri))
pkgs = {p["id"]: p for p in meta["packages"]}
# Only normal (runtime) dependencies reachable from cuecast.
nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
start = next(p["id"] for p in meta["packages"] if p["name"] == "cuecast")
seen, todo = set(), [start]
while todo:
    i = todo.pop()
    if i in seen:
        continue
    seen.add(i)
    for d in nodes[i]["deps"]:
        if any(k["kind"] is None for k in d["dep_kinds"]):
            todo.append(d["pkg"])
seen.discard(start)

# Group crates by identical license text so each text appears once.
groups = {}   # text -> [crate labels]
for pid in sorted(seen, key=lambda i: (pkgs[i]["name"], pkgs[i]["version"])):
    p = pkgs[pid]
    d = os.path.dirname(p["manifest_path"])
    files = sorted(f for f in glob.glob(os.path.join(d, "*"))
                   if os.path.basename(f).upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE")) and os.path.isfile(f))
    label = f"{p['name']} {p['version']} ({p.get('license') or 'see text'})"
    texts = []
    for f in files:
        try:
            texts.append(open(f, encoding="utf-8", errors="replace").read().strip())
        except OSError:
            pass
    if not texts:
        texts = [f"Licensed under {p.get('license') or 'its own terms'}."]
    for t in texts:
        groups.setdefault(t, []).append(label)

out = ["Cuecast includes the following open-source software.", ""]
for text, crates in sorted(groups.items(), key=lambda kv: kv[1][0]):
    out.append("=" * 78)
    out.append("Used by: " + ", ".join(sorted(set(crates))))
    out.append("=" * 78)
    out.append(text)
    out.append("")
open(os.path.join(root, "THIRD_PARTY_LICENSES.txt"), "w").write("\n".join(out) + "\n")
print(f"{len(seen)} crates, {len(groups)} distinct license texts -> THIRD_PARTY_LICENSES.txt", file=sys.stderr)
