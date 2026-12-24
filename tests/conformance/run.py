#!/usr/bin/env python3
"""Replays a fixed scenario against a running server and prints each answer as JSON lines.

    run.py BASE_URL OWNER_KEY CLAUDE_KEY CODEX_KEY > answers.jsonl

Compare the output with tests/fixtures/conformance.jsonl (or another recording) using diff.py. `$name` in arguments refers to a value captured
from an earlier answer.
"""
import json, re, sys, urllib.error, urllib.request

base, *keys = sys.argv[1:]
KEYS = dict(zip(("owner", "claude", "codex"), keys))
saved = {}


def sub(v):
    if isinstance(v, str):
        if re.fullmatch(r"\$\w+", v):
            return saved.get(v[1:])
        return re.sub(r"\$\{(\w+)\}", lambda m: str(saved.get(m[1])), v)
    if isinstance(v, dict):
        return {k: sub(x) for k, x in v.items()}
    if isinstance(v, list):
        return [sub(x) for x in v]
    return v


def http(method, path, who=None, body=None, headers=None):
    h = {"content-type": "application/json", "accept": "application/json, text/event-stream", **(headers or {})}
    if who:
        h["authorization"] = "Bearer " + KEYS.get(who, who)
    req = urllib.request.Request(base + path, method=method, headers=h,
                                 data=None if body is None else json.dumps(body).encode())
    try:
        r = urllib.request.urlopen(req, timeout=90)
    except urllib.error.HTTPError as e:
        r = e
    raw = r.read().decode("utf-8", "replace")
    try:
        data = json.loads(raw)
    except ValueError:
        data = {"_text": raw[:2000]}
    return r.status, data


def call(who, tool, args):
    st, d = http("POST", "/mcp", who, {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                                       "params": {"name": tool, "arguments": sub(args)}},
                 {"mcp-protocol-version": "2025-06-18"})
    res = d.get("result")
    if res is None:
        return {"http": st, "error": d.get("error", d)}
    out = {"isError": bool(res.get("isError"))}
    if "structuredContent" in res:
        out["data"] = res["structuredContent"]
    if out["isError"] or "data" not in out:
        out["content"] = [c.get("text", c.get("type")) for c in res.get("content", [])]
    return out


def dig(d, path):
    for p in path.split("."):
        d = d[int(p)] if isinstance(d, list) else (d or {}).get(p)
    return d


for n, line in enumerate(open(__file__.replace("run.py", "scenario.jsonl"), encoding="utf-8")):
    line = line.strip()
    if not line or line.startswith("//"):
        continue
    s = json.loads(line)
    try:
        if "tool" in s:
            out = call(s["as"], s["tool"], s.get("args", {}))
        else:
            st, d = http(s.get("method", "GET"), sub(s["path"]), s.get("as"), sub(s.get("body")), s.get("headers"))
            out = {"http": st, "data": d}
        for name, path in s.get("save", {}).items():
            try:
                saved[name] = dig(out, path)
            except (KeyError, IndexError, TypeError):
                saved[name] = None
    except Exception as e:  # keep going so one gap doesn't hide the rest
        out = {"exception": type(e).__name__ + ": " + str(e)}
    print(json.dumps({"step": n + 1, "name": s.get("name") or s.get("tool") or s["path"], "as": s.get("as"),
                      "in": s.get("args", s.get("body")), "out": out}, ensure_ascii=False), flush=True)
