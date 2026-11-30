#!/usr/bin/env python3
"""Minimal opaque passthrough SACE stdio adapter (test fixture for live adapter promotion).

Every file is ONE container holding ONE `document` symbol whose body is the whole file, so the
projection is byte-exact by construction. This is the "Day 0" shape a repo has before a real
AST adapter exists for a language (see docs/WRITING_AN_ADAPTER.md).

    passthrough_adapter.py [--language <name>] [--mangle]

`--language` names the containers it imports (default `text`). `--mangle` makes
`project_container` append a trailing comment, so a promotion to it fails the byte-exact gate.
Hashes are left empty on import: the engine recomputes them when it stores the records.
"""

import json
import os
import sys

LANGUAGE = "text"
MANGLE = False


def container_id(path):
    return "ctr_" + LANGUAGE + "_" + "".join(c if c.isalnum() else "_" for c in path)


def import_files(repo_root, files):
    symbols, containers = {}, {}
    for rel in files:
        full = os.path.join(repo_root, rel)
        if not os.path.isfile(full):
            continue
        with open(full, "r", encoding="utf-8", newline="") as handle:
            text = handle.read()
        cid = container_id(rel)
        sid = "sym_" + cid[len("ctr_"):] + "__document"
        symbols[sid] = {
            "symbol_id": sid, "alive": True, "language": LANGUAGE, "kind": "document",
            "display_name": rel, "namespace": rel, "container_id": cid, "parent_id": None,
            "visibility": "public", "body": text, "doc": "",
            "contract": {"contract_hash": "", "language": LANGUAGE, "surface": ""},
            "refs": [], "order_rank": 0, "body_hash": "", "version_hash": "",
            "body_commit": "", "meta_commit": "", "last_commit": "", "sym_ver": 0,
        }
        containers[cid] = {
            "container_id": cid, "language": LANGUAGE, "kind": "file", "path_meta": rel,
            "members": [sid], "dep_order": [], "external_imports": [],
            "ordering_sensitive": True, "order_ver": 0, "container_hash": "",
        }
    return {"snapshot_id": "", "symbols": symbols, "containers": containers}


def project_container(snapshot, cid):
    ctr = snapshot["containers"].get(cid)
    if ctr is None:
        raise ValueError("container `%s` not found" % cid)
    text, maps = "", []
    for sid in ctr["members"]:
        sv = snapshot["symbols"].get(sid)
        if sv is None or not sv["alive"]:
            continue
        start = len(text.encode("utf-8"))
        text += sv["body"]
        maps.append({"start_byte": start, "end_byte": len(text.encode("utf-8")),
                     "symbol_id": sid, "line_offset": 0})
    if MANGLE:
        text += "\n-- mangled by passthrough_adapter.py --mangle\n"
    return {"files": {ctr["path_meta"]: text}, "maps": {ctr["path_meta"]: maps}}


def handle(method, params):
    if method == "classify_compat":
        return {"compat": "Identical"}
    if method == "impacted":
        return {"impacted": []}
    if method == "compute_derived_writes":
        return {"derived_writes": {}}
    if method == "validate_scoped":
        return {"diagnostics": []}
    if method == "analyze_symbol":
        sv = params["snapshot"]["symbols"][params["symbol_id"]]
        return {"refs": sv.get("refs", []), "contract": sv["contract"]}
    if method == "parse_symbol":
        return {"ok": True, "kind": "document", "display_name": "document"}
    if method == "project_container":
        return project_container(params["snapshot"], params["container_id"])
    if method == "import_files":
        return import_files(params["repo_root"], params.get("files") or [])
    raise ValueError("unsupported method `%s`" % method)


def main():
    global LANGUAGE, MANGLE
    args = sys.argv[1:]
    if "--language" in args:
        LANGUAGE = args[args.index("--language") + 1]
    MANGLE = "--mangle" in args
    for line in sys.stdin:
        if not line.strip():
            continue
        req = json.loads(line)
        try:
            reply = {"id": req.get("id", 0), "ok": True,
                     "result": handle(req["method"], req.get("params") or {})}
        except Exception as exc:  # noqa: BLE001 - every failure becomes a JSON-RPC error
            reply = {"id": req.get("id", 0), "ok": False, "error": str(exc)}
        sys.stdout.write(json.dumps(reply) + "\n")
        sys.stdout.flush()


if __name__ == "__main__":
    main()
